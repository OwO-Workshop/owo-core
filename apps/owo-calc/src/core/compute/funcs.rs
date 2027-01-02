//! Pure non-recursive user functions (`fn name(args) = expr`), compact zero-Box arena expression
//! parser, and fast streaming compute-tab evaluator (`COMP-INV-06`).
//!
//! Enforces:
//! - Static direct & mutual recursion rejection at `FnRegistry::register` time (`RecursionNotAllowed`).
//! - Static and runtime call-depth cap `MAX_FN_CALL_DEPTH = 8` (`CallDepthExceeded`).
//! - Lexical parameter binding with zero side effects on caller variables.
//! - Reusable flat `ExprTree` arena + generation-cleared inline `VarTable` so 512-line tabs
//!   evaluate well under `< 150 µs`.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::core::limits::{validate_tab_source, MAX_EXPR_DEPTH, MAX_IDENT_LEN, MAX_VECTOR_LEN};
use crate::core::number::{parse_int_radix, Dec128, FiniteF64, Scalar, MAX_SCALE};

use super::budget::{EvalBudget, MemoryBudgetKind};
use super::fx::{CurrencyCode, FxTable};
use super::plot::{build_histogram, build_sparkline, sample_plot, MAX_PLOT_SAMPLES};
use super::stats;
use super::units::{Quantity, Unit, UnitContext};
use super::vector::Vector;
use super::{ComputeError, Value};

/// Maximum static and runtime user-function call-chain depth (`COMP-INV-06`).
pub const MAX_FN_CALL_DEPTH: usize = 8;

/// Maximum parameter count permitted on a single user-defined function.
pub const MAX_FN_PARAMS: usize = 16;

/// Exact 28-decimal approximation of `π` for built-in `pi` / `π`.
const PI_LITERAL: &str = "3.1415926535897932384626433833";

/// Exact 28-decimal approximation of Euler's `e` for built-in `e`.
const E_LITERAL: &str = "2.7182818284590452353602874714";

/// Open-addressed slot capacity for `VarTable` (power of 2; > 2x `MAX_TAB_LINES = 512`).
const VAR_TABLE_SLOTS: usize = 1_024;
const VAR_TABLE_MASK: usize = VAR_TABLE_SLOTS - 1;

/// Reserved identifiers that cannot be bound as user function names.
const RESERVED_FN_NAMES: &[&str] = &[
    "prev",
    "in",
    "fn",
    "rate",
    "linspace",
    "sum",
    "mean",
    "median",
    "stdev",
    "stdev_sample",
    "var",
    "var_sample",
    "min",
    "max",
    "p50",
    "p90",
    "p95",
    "p99",
    "percentile",
    "count",
    "sort",
    "abs",
    "round",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "atan2",
    "exp",
    "ln",
    "log10",
    "log2",
    "sqrt",
    "gamma",
    "plot",
    "hist",
    "sparkline",
];

/// Compact inline identifier (`<= 16` bytes keeps `KeySlot` 24 B so `VarTable::keys` stays in
/// 24 KiB L1d; longer valid identifiers `17..=64` fall back to `overflow` map seamlessly).
const INLINE_IDENT_MAX: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
struct IdentBuf {
    buf: [u8; INLINE_IDENT_MAX],
    len: u8,
}

impl IdentBuf {
    const EMPTY: Self = Self {
        buf: [0u8; INLINE_IDENT_MAX],
        len: 0,
    };

    #[inline]
    fn from_str(s: &str) -> Self {
        let mut buf = [0u8; INLINE_IDENT_MAX];
        let bytes = s.as_bytes();
        let n = bytes.len().min(INLINE_IDENT_MAX);
        buf[..n].copy_from_slice(&bytes[..n]);
        Self { buf, len: n as u8 }
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..usize::from(self.len)]).unwrap_or("")
    }

    #[inline]
    fn eq_str(&self, s: &str) -> bool {
        let n = usize::from(self.len);
        let bytes = s.as_bytes();
        n == bytes.len() && &self.buf[..n] == bytes
    }
}

impl std::fmt::Debug for IdentBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

#[inline]
fn fnv1a_hash(s: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h as usize
}

#[derive(Debug, Clone, Copy)]
struct KeySlot {
    gen: u32,
    val_idx: u16,
    key: IdentBuf,
}

/// L1-cache-resident generation-cleared open-addressed variable table (`24 KiB` key array +
/// dense packed `values` vec, `O(1)` lookup, zero `String` allocs, `O(1)` `clear()`).
#[derive(Debug, Clone)]
struct VarTable {
    keys: Vec<KeySlot>,
    values: Vec<Value>,
    gen: u32,
    overflow: BTreeMap<String, Value>,
}

impl Default for VarTable {
    fn default() -> Self {
        Self::new()
    }
}

impl VarTable {
    fn new() -> Self {
        let dummy = KeySlot {
            gen: 0,
            val_idx: 0,
            key: IdentBuf::EMPTY,
        };
        Self {
            keys: vec![dummy; VAR_TABLE_SLOTS],
            values: Vec::with_capacity(512),
            gen: 1,
            overflow: BTreeMap::new(),
        }
    }

    fn clear(&mut self) {
        self.values.clear();
        if !self.overflow.is_empty() {
            self.overflow.clear();
        }
        let next = self.gen.wrapping_add(1);
        if next == 0 {
            for slot in &mut self.keys {
                slot.gen = 0;
            }
            self.gen = 1;
        } else {
            self.gen = next;
        }
    }

    #[inline]
    fn get(&self, name: &str) -> Option<&Value> {
        if name.len() > INLINE_IDENT_MAX {
            return self.overflow.get(name);
        }
        let mut idx = fnv1a_hash(name) & VAR_TABLE_MASK;
        for _ in 0..VAR_TABLE_SLOTS {
            let slot = &self.keys[idx];
            if slot.gen != self.gen {
                return if self.overflow.is_empty() {
                    None
                } else {
                    self.overflow.get(name)
                };
            }
            if slot.key.eq_str(name) {
                return self.values.get(usize::from(slot.val_idx));
            }
            idx = (idx + 1) & VAR_TABLE_MASK;
        }
        self.overflow.get(name)
    }

    /// Inserts or updates `name`, returning `Some(val_idx)` when stored in the dense inline pool.
    #[inline]
    fn insert(&mut self, name: &str, val: Value) -> Option<usize> {
        if name.len() > INLINE_IDENT_MAX || self.values.len() >= 768 {
            if let Some(existing_idx) = self.find_inline_idx(name) {
                if let Some(slot) = self.values.get_mut(existing_idx) {
                    *slot = val;
                    return Some(existing_idx);
                }
            }
            self.overflow.insert(name.to_owned(), val);
            return None;
        }
        let mut idx = fnv1a_hash(name) & VAR_TABLE_MASK;
        for _ in 0..VAR_TABLE_SLOTS {
            let slot = &mut self.keys[idx];
            if slot.gen != self.gen {
                let val_idx = self.values.len();
                self.values.push(val);
                slot.gen = self.gen;
                slot.val_idx = val_idx as u16;
                slot.key = IdentBuf::from_str(name);
                return Some(val_idx);
            }
            if slot.key.eq_str(name) {
                let val_idx = usize::from(slot.val_idx);
                if let Some(vslot) = self.values.get_mut(val_idx) {
                    *vslot = val;
                }
                return Some(val_idx);
            }
            idx = (idx + 1) & VAR_TABLE_MASK;
        }
        self.overflow.insert(name.to_owned(), val);
        None
    }

    #[inline]
    fn get_by_idx(&self, val_idx: usize) -> Option<&Value> {
        self.values.get(val_idx)
    }

    fn find_inline_idx(&self, name: &str) -> Option<usize> {
        let mut idx = fnv1a_hash(name) & VAR_TABLE_MASK;
        for _ in 0..VAR_TABLE_SLOTS {
            let slot = &self.keys[idx];
            if slot.gen != self.gen {
                return None;
            }
            if slot.key.eq_str(name) {
                return Some(usize::from(slot.val_idx));
            }
            idx = (idx + 1) & VAR_TABLE_MASK;
        }
        None
    }

    fn to_btree_map(&self) -> BTreeMap<String, Value> {
        let mut out = self.overflow.clone();
        for slot in &self.keys {
            if slot.gen == self.gen {
                if let Some(val) = self.values.get(usize::from(slot.val_idx)) {
                    out.insert(slot.key.as_str().to_owned(), val.clone());
                }
            }
        }
        out
    }
}

/// Zero-clone reference to the most recent evaluated line value (`prev`).
#[derive(Debug, Clone)]
enum PrevRef {
    None,
    VarIdx(usize),
    Owned(Value),
}

/// Fixed-capacity stack call frame tracker indexed by `FnRegistry::fns` position (exact identity
/// for all 1..=64-byte function names without string truncation).
#[derive(Debug, Clone)]
struct CallStack {
    frames: [usize; MAX_FN_CALL_DEPTH],
    len: usize,
}

impl CallStack {
    const fn new() -> Self {
        Self {
            frames: [0; MAX_FN_CALL_DEPTH],
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn push(&mut self, fn_idx: usize, name: &str) -> Result<(), ComputeError> {
        if self.frames[..self.len].contains(&fn_idx) {
            return Err(ComputeError::RecursionNotAllowed {
                fn_name: name.to_owned(),
            });
        }
        if self.len >= MAX_FN_CALL_DEPTH {
            return Err(ComputeError::CallDepthExceeded {
                max_depth: MAX_FN_CALL_DEPTH,
            });
        }
        self.frames[self.len] = fn_idx;
        self.len += 1;
        Ok(())
    }

    fn pop(&mut self) {
        if self.len > 0 {
            self.len -= 1;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExprId(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnaryOp {
    Neg,
    Pos,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    BitAnd,
    BitOr,
    Shl,
    Shr,
}

#[derive(Clone, Copy)]
struct TreeCtx<'a> {
    fns: &'a FnRegistry,
    tree: &'a ExprTree,
    text: &'a str,
    locals: &'a [(&'a str, &'a Value)],
}

#[derive(Debug, Clone, Copy)]
enum EvalFrame {
    Node(ExprId),
    Unary(UnaryOp),
    Binary(BinaryOp),
    Convert(Unit),
    Range,
    VectorLit(usize),
    Call {
        name_start: u32,
        name_end: u32,
        argc: usize,
    },
}

/// Flat 16-byte `Copy` expression node indexing compact side tables inside its owning [`ExprTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprNode {
    Literal(u32),
    Var {
        start: u32,
        end: u32,
    },
    Unary {
        op: UnaryOp,
        expr: ExprId,
    },
    Binary {
        op: BinaryOp,
        lhs: ExprId,
        rhs: ExprId,
    },
    Convert {
        expr: ExprId,
        unit_idx: u32,
    },
    Range {
        start: ExprId,
        end: ExprId,
    },
    VectorLit {
        items_start: u32,
        items_len: u32,
    },
    Call {
        name_start: u32,
        name_end: u32,
        args_start: u32,
        args_len: u32,
    },
}

/// Reusable arena-backed expression tree with 16-byte nodes and zero per-node heap allocations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExprTree {
    text: String,
    nodes: Vec<ExprNode>,
    literals: Vec<Quantity>,
    units: Vec<Unit>,
    arg_lists: Vec<ExprId>,
    root: Option<ExprId>,
}

impl ExprTree {
    /// Clears stored nodes while retaining allocated capacities for subsequent lines.
    pub fn clear(&mut self) {
        self.text.clear();
        self.nodes.clear();
        self.literals.clear();
        self.units.clear();
        self.arg_lists.clear();
        self.root = None;
    }

    #[inline]
    fn slice_in(text: &str, start: u32, end: u32) -> &str {
        text.get((start as usize)..(end as usize)).unwrap_or("")
    }

    #[inline]
    fn slice(&self, start: u32, end: u32) -> &str {
        Self::slice_in(&self.text, start, end)
    }

    #[inline]
    fn push_node(&mut self, node: ExprNode) -> ExprId {
        let id = ExprId(self.nodes.len() as u32);
        self.nodes.push(node);
        id
    }

    #[inline]
    fn push_literal(&mut self, q: Quantity) -> ExprId {
        let idx = self.literals.len() as u32;
        self.literals.push(q);
        self.push_node(ExprNode::Literal(idx))
    }

    #[inline]
    fn push_convert(&mut self, expr: ExprId, target: Unit) -> ExprId {
        let unit_idx = self.units.len() as u32;
        self.units.push(target);
        self.push_node(ExprNode::Convert { expr, unit_idx })
    }

    #[inline]
    fn push_arg_list(&mut self, items: &[ExprId]) -> (u32, u32) {
        let start = self.arg_lists.len() as u32;
        self.arg_lists.extend_from_slice(items);
        (start, items.len() as u32)
    }
}

/// Pure user-defined function (`fn name(p1, p2) = body`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserFn {
    /// Function identifier.
    pub name: String,
    /// Ordered unique lexical parameter names.
    pub params: Vec<String>,
    /// Parsed pure body expression tree.
    pub body: ExprTree,
}

/// Registry of pure user-defined functions enforcing static non-recursion and call depth `<= 8`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FnRegistry {
    fns: Vec<Arc<UserFn>>,
}

impl FnRegistry {
    /// Creates an empty function registry.
    #[must_use]
    pub const fn new() -> Self {
        Self { fns: Vec::new() }
    }

    /// Clears all registered user functions while retaining Vec capacity.
    pub fn clear(&mut self) {
        self.fns.clear();
    }

    /// Looks up a registered user function by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&UserFn> {
        self.fns.iter().find(|f| f.name == name).map(Arc::as_ref)
    }

    /// Looks up a registered user function index by name (zero atomic ops).
    #[inline]
    fn get_index(&self, name: &str) -> Option<usize> {
        self.fns.iter().position(|f| f.name == name)
    }

    /// Validates and registers `func`, statically rejecting direct/mutual recursion and any call
    /// chain deeper than [`MAX_FN_CALL_DEPTH`] (`8`) in `O(V + E)` memoized DFS across all
    /// registered functions (including top-down forward declarations and `plot(fn, ...)` refs).
    pub fn register(&mut self, func: UserFn) -> Result<(), ComputeError> {
        if !is_valid_ident(&func.name) || RESERVED_FN_NAMES.contains(&func.name.as_str()) {
            return Err(ComputeError::Parse {
                message: format!("invalid or reserved function name '{}'", func.name),
            });
        }
        if func.params.len() > MAX_FN_PARAMS {
            return Err(ComputeError::Parse {
                message: format!(
                    "function '{}' exceeds maximum parameter count ({MAX_FN_PARAMS})",
                    func.name
                ),
            });
        }
        for (i, p) in func.params.iter().enumerate() {
            if !is_valid_ident(p) || p == "prev" || func.params[..i].iter().any(|prev| prev == p) {
                return Err(ComputeError::Parse {
                    message: format!("invalid or duplicate parameter '{p}' in fn '{}'", func.name),
                });
            }
        }

        let override_idx = self.fns.iter().position(|f| f.name == func.name);
        let candidate_idx = override_idx.unwrap_or(self.fns.len());
        let n_nodes = if override_idx.is_some() {
            self.fns.len()
        } else {
            self.fns.len() + 1
        };

        // 3-color memoized DFS prevents exponential `O(k^8)` traversal on fan-out DAGs.
        let mut stack_states = [VisitState::Unvisited; 32];
        let mut heap_states: Vec<VisitState>;
        let states: &mut [VisitState] = if n_nodes <= stack_states.len() {
            &mut stack_states[..n_nodes]
        } else {
            heap_states = vec![VisitState::Unvisited; n_nodes];
            &mut heap_states
        };
        let depth = self.measure_depth_memo(candidate_idx, candidate_idx, &func, states, 1)?;
        if depth > MAX_FN_CALL_DEPTH {
            return Err(ComputeError::CallDepthExceeded {
                max_depth: MAX_FN_CALL_DEPTH,
            });
        }
        for idx in 0..n_nodes {
            if matches!(states[idx], VisitState::Unvisited) {
                let d = self.measure_depth_memo(idx, candidate_idx, &func, states, 1)?;
                if d > MAX_FN_CALL_DEPTH {
                    return Err(ComputeError::CallDepthExceeded {
                        max_depth: MAX_FN_CALL_DEPTH,
                    });
                }
            }
        }

        let arc = Arc::new(func);
        if let Some(idx) = override_idx {
            self.fns[idx] = arc;
        } else {
            self.fns.push(arc);
        }
        Ok(())
    }

    fn find_node_with_candidate(
        &self,
        name: &str,
        candidate_idx: usize,
        candidate: &UserFn,
    ) -> Option<usize> {
        if name == candidate.name {
            Some(candidate_idx)
        } else {
            self.fns.iter().position(|f| f.name == name)
        }
    }

    fn measure_depth_memo(
        &self,
        node_idx: usize,
        candidate_idx: usize,
        candidate: &UserFn,
        states: &mut [VisitState],
        chain_len: usize,
    ) -> Result<usize, ComputeError> {
        match states[node_idx] {
            VisitState::Visiting => {
                return Err(ComputeError::RecursionNotAllowed {
                    fn_name: candidate.name.clone(),
                });
            }
            VisitState::Done(d) => {
                if chain_len - 1 + d > MAX_FN_CALL_DEPTH {
                    return Err(ComputeError::CallDepthExceeded {
                        max_depth: MAX_FN_CALL_DEPTH,
                    });
                }
                return Ok(d);
            }
            VisitState::Unvisited => {}
        }

        states[node_idx] = VisitState::Visiting;
        let target: &UserFn = if node_idx == candidate_idx {
            candidate
        } else {
            self.fns[node_idx].as_ref()
        };

        let mut max_child = 0usize;
        for node in &target.body.nodes {
            let ExprNode::Call {
                name_start,
                name_end,
                args_start,
                args_len,
            } = *node
            else {
                continue;
            };
            let callee = target.body.slice(name_start, name_end);
            if let Some(child_idx) = self.find_node_with_candidate(callee, candidate_idx, candidate)
            {
                if matches!(states[child_idx], VisitState::Visiting) {
                    return Err(ComputeError::RecursionNotAllowed {
                        fn_name: candidate.name.clone(),
                    });
                }
                if chain_len >= MAX_FN_CALL_DEPTH {
                    return Err(ComputeError::CallDepthExceeded {
                        max_depth: MAX_FN_CALL_DEPTH,
                    });
                }
                let child_depth = self.measure_depth_memo(
                    child_idx,
                    candidate_idx,
                    candidate,
                    states,
                    chain_len + 1,
                )?;
                max_child = max_child.max(child_depth);
            }
            if callee == "plot" && args_len >= 1 {
                if let Some(&arg0_id) = target.body.arg_lists.get(args_start as usize) {
                    if let Some(ExprNode::Var { start, end }) =
                        target.body.nodes.get(arg0_id.0 as usize).copied()
                    {
                        let plot_ref = target.body.slice(start, end);
                        if plot_ref != "x" {
                            if let Some(child_idx) =
                                self.find_node_with_candidate(plot_ref, candidate_idx, candidate)
                            {
                                if matches!(states[child_idx], VisitState::Visiting) {
                                    return Err(ComputeError::RecursionNotAllowed {
                                        fn_name: candidate.name.clone(),
                                    });
                                }
                                if chain_len >= MAX_FN_CALL_DEPTH {
                                    return Err(ComputeError::CallDepthExceeded {
                                        max_depth: MAX_FN_CALL_DEPTH,
                                    });
                                }
                                let child_depth = self.measure_depth_memo(
                                    child_idx,
                                    candidate_idx,
                                    candidate,
                                    states,
                                    chain_len + 1,
                                )?;
                                max_child = max_child.max(child_depth);
                            }
                        }
                    }
                }
            }
        }

        let depth = 1 + max_child;
        if depth > MAX_FN_CALL_DEPTH {
            return Err(ComputeError::CallDepthExceeded {
                max_depth: MAX_FN_CALL_DEPTH,
            });
        }
        states[node_idx] = VisitState::Done(depth);
        Ok(depth)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Unvisited,
    Visiting,
    Done(usize),
}

/// Summary outcome produced by [`ComputeEnv::eval_tab`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeTabResult {
    /// Total logical lines scanned (`<= 512`).
    pub line_count: usize,
    /// Number of non-empty compute lines evaluated.
    pub evaluated_lines: usize,
    /// Number of per-line errors encountered.
    pub error_count: usize,
    /// Last successfully computed value on the tab.
    pub last_value: Option<Value>,
    /// Aggregate evaluation steps consumed (`<= MAX_EVAL_STEPS_PER_TAB`).
    pub steps_used: usize,
    /// Aggregate vector elements allocated in this tab (`<= MAX_TAB_TOTAL_ELEMENTS`).
    pub tab_elements: usize,
}

/// Stateful pure evaluation environment for compute expressions, units, FX, vectors, functions,
/// and charts.
#[derive(Debug, Clone)]
pub struct ComputeEnv {
    vars: VarTable,
    prev: PrevRef,
    /// Pure user-defined function registry.
    pub fns: FnRegistry,
    /// Strictly offline FX rate table.
    pub fx: FxTable,
    /// Configurable CSS typography unit context (`16px` default).
    pub unit_ctx: UnitContext,
    /// Unified memory and CPU step budget.
    pub budget: EvalBudget,
    scratch_tree: ExprTree,
    call_stack: CallStack,
    scratch_fx: FxTable,
    eval_work: Vec<EvalFrame>,
    eval_vals: Vec<Value>,
}

impl Default for ComputeEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl ComputeEnv {
    /// Creates a new compute environment with default limits, USD pivot FX table, and `16px` CSS root.
    #[must_use]
    pub fn new() -> Self {
        Self {
            vars: VarTable::new(),
            prev: PrevRef::None,
            fns: FnRegistry::new(),
            fx: FxTable::default(),
            unit_ctx: UnitContext::default(),
            budget: EvalBudget::new(),
            scratch_tree: ExprTree::default(),
            call_stack: CallStack::new(),
            scratch_fx: FxTable::default(),
            eval_work: Vec::with_capacity(64),
            eval_vals: Vec::with_capacity(32),
        }
    }

    /// Creates a compute environment with a custom [`UnitContext`].
    #[must_use]
    pub fn with_unit_context(unit_ctx: UnitContext) -> Self {
        Self {
            unit_ctx,
            ..Self::new()
        }
    }

    /// Returns the most recent evaluated line value (`prev`), if any.
    #[must_use]
    pub fn prev(&self) -> Option<&Value> {
        match &self.prev {
            PrevRef::None => None,
            PrevRef::VarIdx(idx) => self.vars.get_by_idx(*idx),
            PrevRef::Owned(v) => Some(v),
        }
    }

    /// Looks up a bound tab variable by name.
    #[must_use]
    pub fn get_var(&self, name: &str) -> Option<&Value> {
        self.vars.get(name)
    }

    /// Returns a deterministic sorted snapshot of all bound tab variables.
    #[must_use]
    pub fn vars_snapshot(&self) -> BTreeMap<String, Value> {
        self.vars.to_btree_map()
    }

    /// Evaluates a single compute line (`rate`, `fn`, assignment `x = ...`, comment, or expression).
    pub fn eval_line(&mut self, line: &str) -> Result<Option<Value>, ComputeError> {
        if self.eval_line_in_place(line)? {
            Ok(self.prev().cloned())
        } else {
            Ok(None)
        }
    }

    fn eval_line_in_place(&mut self, line: &str) -> Result<bool, ComputeError> {
        let trimmed = line.trim();
        let bytes = trimmed.as_bytes();
        if bytes.is_empty()
            || bytes[0] == b'#'
            || bytes[0] == b'>'
            || (bytes[0] == b'/' && bytes.get(1) == Some(&b'/'))
            || trimmed == "---"
        {
            return Ok(false);
        }
        let (code, eq_pos) = scan_line_comment_and_eq(trimmed);
        if code.is_empty() {
            return Ok(false);
        }

        let first_b = code.as_bytes()[0];
        if first_b == b'r' {
            if let Some(rest) = strip_keyword(code, "rate") {
                if !rest.starts_with('=') {
                    let (cur_raw, rhs) =
                        rest.split_once('=').ok_or_else(|| ComputeError::Parse {
                            message: "expected 'rate <CUR> = <value>'".to_owned(),
                        })?;
                    let currency = CurrencyCode::parse(cur_raw.trim())?;
                    let val = self.eval_expr_str(rhs.trim())?;
                    let rate = expect_quantity(&val)?.as_dimensionless_scalar()?.to_dec128()?;
                    self.fx.set_rate(currency, rate)?;
                    return Ok(false);
                }
            }
        } else if first_b == b'f' && strip_keyword(code, "fn").is_some() {
            let func = parse_fn_def(code, &self.unit_ctx)?;
            self.fns.register(func)?;
            return Ok(false);
        }

        if let Some(eq_idx) = eq_pos {
            let lhs = code[..eq_idx].trim();
            if is_valid_ident(lhs) {
                if lhs == "prev" {
                    return Err(ComputeError::Parse {
                        message: "cannot assign to reserved identifier 'prev'".to_owned(),
                    });
                }
                let rhs = code[eq_idx + 1..].trim();
                let val = self.eval_expr_str(rhs)?;
                if let Some(idx) = self.vars.insert(lhs, val) {
                    self.prev = PrevRef::VarIdx(idx);
                } else if let Some(stored) = self.vars.get(lhs).cloned() {
                    self.prev = PrevRef::Owned(stored);
                }
                return Ok(true);
            }
        }

        let val = self.eval_expr_str(code)?;
        self.prev = PrevRef::Owned(val);
        Ok(true)
    }

    /// Evaluates a single expression string in one pass via `DirectEval` (falling back to the
    /// reusable `ExprTree` arena only when lazy `plot(...)` sampling is present).
    ///
    /// Restores [`Self::budget`] if `DirectEval` fails with [`ComputeError::Parse`] so malformed
    /// expressions leave zero leaked element or step charges.
    pub fn eval_expr_str(&mut self, expr: &str) -> Result<Value, ComputeError> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Err(ComputeError::Parse {
                message: "empty expression".to_owned(),
            });
        }
        if trimmed.as_bytes().contains(&b'(') && trimmed.contains("plot") {
            let mut tree = std::mem::take(&mut self.scratch_tree);
            parse_expr_into_borrowed(trimmed, &self.unit_ctx, &mut tree)?;
            let root = tree.root.ok_or_else(|| ComputeError::Parse {
                message: "empty expression".to_owned(),
            })?;
            self.call_stack.clear();
            let fns = std::mem::take(&mut self.fns);
            let res = self.eval_tree_node(&fns, &tree, trimmed, root, &[]);
            self.fns = fns;
            self.call_stack.clear();
            self.scratch_tree = tree;
            return res;
        }
        self.call_stack.clear();
        let saved_budget = self.budget;
        let ctx = self.unit_ctx;
        let mut sink = DirectEval { env: self };
        let res = parse_with_builder(trimmed, &ctx, &mut sink);
        sink.env.call_stack.clear();
        if matches!(res, Err(ComputeError::Parse { .. })) {
            self.budget = saved_budget;
        }
        res
    }

    /// Evaluates a pre-parsed [`ExprTree`].
    pub fn eval_tree(&mut self, tree: &ExprTree) -> Result<Value, ComputeError> {
        let root = tree.root.ok_or_else(|| ComputeError::Parse {
            message: "empty expression tree".to_owned(),
        })?;
        self.call_stack.clear();
        let fns = std::mem::take(&mut self.fns);
        let res = self.eval_tree_node(&fns, tree, &tree.text, root, &[]);
        self.fns = fns;
        self.call_stack.clear();
        res
    }

    /// Evaluates an entire `<= 512`-line compute tab deterministically while enforcing
    /// `MAX_TAB_BYTES` and `MAX_TAB_LINES`.
    ///
    /// Contract:
    /// - Clears tab variables, `prev`, and user functions, replaces this tab's prior footprint in
    ///   `workbook_elements` via [`EvalBudget::replace_tab`], and scopes `.mmd` `rate` directives
    ///   to this evaluation (restoring [`Self::fx`] to its prior base table before returning).
    /// - Per-line syntax/math errors increment `error_count` and continue; tab-size,
    ///   [`ComputeError::MemoryBudgetExceeded`], and [`ComputeError::StepBudgetExceeded`] abort
    ///   immediately and return `Err`.
    pub fn eval_tab(&mut self, source: &str) -> Result<ComputeTabResult, ComputeError> {
        if source.len() > crate::core::limits::MAX_TAB_BYTES {
            return Err(ComputeError::Parse {
                message: validate_tab_source(source)
                    .err()
                    .map_or_else(|| "payload too large".to_owned(), |e| e.to_string()),
            });
        }
        // Fast newline scan avoids double-pass UTF-8 line counting on the < 150 us hot path.
        let line_count = if source.is_empty() {
            0
        } else {
            let nl = source.as_bytes().iter().filter(|&&b| b == b'\n').count();
            if source.as_bytes().last() == Some(&b'\n') {
                nl
            } else {
                nl + 1
            }
        };
        if line_count > crate::core::limits::MAX_TAB_LINES {
            return Err(ComputeError::Parse {
                message: validate_tab_source(source)
                    .err()
                    .map_or_else(|| "line limit exceeded".to_owned(), |e| e.to_string()),
            });
        }

        self.vars.clear();
        self.prev = PrevRef::None;
        self.fns.clear();
        self.budget.replace_tab();
        self.scratch_fx.copy_from(&self.fx);

        let mut evaluated_lines = 0usize;
        let mut error_count = 0usize;

        for line in source.lines() {
            match self.eval_line_in_place(line) {
                Ok(true) => {
                    evaluated_lines += 1;
                }
                Ok(false) => {}
                Err(
                    err @ (ComputeError::StepBudgetExceeded { .. }
                    | ComputeError::MemoryBudgetExceeded { .. }),
                ) => {
                    self.fx.copy_from(&self.scratch_fx);
                    return Err(err);
                }
                Err(_) => {
                    error_count += 1;
                }
            }
        }

        self.fx.copy_from(&self.scratch_fx);
        Ok(ComputeTabResult {
            line_count,
            evaluated_lines,
            error_count,
            last_value: self.prev().cloned(),
            steps_used: self.budget.steps.steps_used(),
            tab_elements: self.budget.memory.tab_elements(),
        })
    }

    fn eval_tree_node(
        &mut self,
        fns: &FnRegistry,
        tree: &ExprTree,
        text: &str,
        root: ExprId,
        locals: &[(&str, &Value)],
    ) -> Result<Value, ComputeError> {
        let ctx = TreeCtx {
            fns,
            tree,
            text,
            locals,
        };
        self.eval_tree_bounded(ctx, root, 0)
    }

    // Bounded register recursion (`< 32` frames) keeps common `fn` bodies allocation-free while
    // transparently spilling deep left-skewed ASTs (`x+1+...+1`) onto the explicit heap stack.
    fn eval_tree_bounded(
        &mut self,
        ctx: TreeCtx<'_>,
        id: ExprId,
        node_depth: usize,
    ) -> Result<Value, ComputeError> {
        if node_depth >= 32 {
            let work_base = self.eval_work.len();
            let val_base = self.eval_vals.len();
            let res = self.eval_tree_iter(ctx, id, work_base, val_base);
            self.eval_work.truncate(work_base);
            self.eval_vals.truncate(val_base);
            return res;
        }
        self.budget.steps.charge_one()?;
        let node = ctx
            .tree
            .nodes
            .get(id.0 as usize)
            .copied()
            .ok_or_else(|| ComputeError::Parse {
                message: "invalid expression node id".to_owned(),
            })?;
        match node {
            ExprNode::Literal(lit_idx) => {
                let q = ctx
                    .tree
                    .literals
                    .get(lit_idx as usize)
                    .copied()
                    .ok_or_else(|| ComputeError::Parse {
                        message: "invalid literal index".to_owned(),
                    })?;
                Ok(Value::Scalar(q))
            }
            ExprNode::Var { start, end } => {
                let name = ExprTree::slice_in(ctx.text, start, end);
                self.resolve_var(name, ctx.locals)
            }
            ExprNode::Unary { op, expr } => {
                let val = self.eval_tree_bounded(ctx, expr, node_depth + 1)?;
                self.eval_unary(op, val)
            }
            ExprNode::Binary { op, lhs, rhs } => {
                let lval = self.eval_tree_bounded(ctx, lhs, node_depth + 1)?;
                let rval = self.eval_tree_bounded(ctx, rhs, node_depth + 1)?;
                self.eval_binary(op, lval, rval)
            }
            ExprNode::Convert { expr, unit_idx } => {
                let target = ctx
                    .tree
                    .units
                    .get(unit_idx as usize)
                    .copied()
                    .ok_or_else(|| ComputeError::Parse {
                        message: "invalid target unit index".to_owned(),
                    })?;
                let val = self.eval_tree_bounded(ctx, expr, node_depth + 1)?;
                self.eval_convert(val, target)
            }
            ExprNode::Range { start, end } => {
                let s = self.eval_tree_bounded(ctx, start, node_depth + 1)?;
                let e = self.eval_tree_bounded(ctx, end, node_depth + 1)?;
                self.eval_range(s, e)
            }
            ExprNode::VectorLit { .. } | ExprNode::Call { .. } => {
                let work_base = self.eval_work.len();
                let val_base = self.eval_vals.len();
                let res = self.eval_tree_iter(ctx, id, work_base, val_base);
                self.eval_work.truncate(work_base);
                self.eval_vals.truncate(val_base);
                res
            }
        }
    }

    // Explicit heap-stack AST evaluation eliminates Rust stack overflow on left-skewed trees
    // (such as a 20,000-term sum inside a `fn` body or `plot(...)`) while reusing `eval_work`/`eval_vals`.
    fn eval_tree_iter(
        &mut self,
        ctx: TreeCtx<'_>,
        root: ExprId,
        work_base: usize,
        val_base: usize,
    ) -> Result<Value, ComputeError> {
        self.eval_work.push(EvalFrame::Node(root));
        while self.eval_work.len() > work_base {
            let Some(frame) = self.eval_work.pop() else {
                break;
            };
            match frame {
                EvalFrame::Node(id) => {
                    self.budget.steps.charge_one()?;
                    let node = ctx
                        .tree
                        .nodes
                        .get(id.0 as usize)
                        .copied()
                        .ok_or_else(|| ComputeError::Parse {
                            message: "invalid expression node id".to_owned(),
                        })?;
                    match node {
                        ExprNode::Literal(lit_idx) => {
                            let q = ctx
                                .tree
                                .literals
                                .get(lit_idx as usize)
                                .copied()
                                .ok_or_else(|| ComputeError::Parse {
                                    message: "invalid literal index".to_owned(),
                                })?;
                            self.eval_vals.push(Value::Scalar(q));
                        }
                        ExprNode::Var { start, end } => {
                            let name = ExprTree::slice_in(ctx.text, start, end);
                            let val = self.resolve_var(name, ctx.locals)?;
                            self.eval_vals.push(val);
                        }
                        ExprNode::Unary { op, expr } => {
                            self.eval_work.push(EvalFrame::Unary(op));
                            self.eval_work.push(EvalFrame::Node(expr));
                        }
                        ExprNode::Binary { op, lhs, rhs } => {
                            self.eval_work.push(EvalFrame::Binary(op));
                            self.eval_work.push(EvalFrame::Node(rhs));
                            self.eval_work.push(EvalFrame::Node(lhs));
                        }
                        ExprNode::Convert { expr, unit_idx } => {
                            let target = ctx
                                .tree
                                .units
                                .get(unit_idx as usize)
                                .copied()
                                .ok_or_else(|| ComputeError::Parse {
                                    message: "invalid target unit index".to_owned(),
                                })?;
                            self.eval_work.push(EvalFrame::Convert(target));
                            self.eval_work.push(EvalFrame::Node(expr));
                        }
                        ExprNode::Range { start, end } => {
                            self.eval_work.push(EvalFrame::Range);
                            self.eval_work.push(EvalFrame::Node(end));
                            self.eval_work.push(EvalFrame::Node(start));
                        }
                        ExprNode::VectorLit {
                            items_start,
                            items_len,
                        } => {
                            let start_i = items_start as usize;
                            let end_i = start_i + (items_len as usize);
                            let item_ids = ctx
                                .tree
                                .arg_lists
                                .get(start_i..end_i)
                                .ok_or_else(|| ComputeError::Parse {
                                    message: "invalid vector literal slice".to_owned(),
                                })?;
                            self.eval_work.push(EvalFrame::VectorLit(item_ids.len()));
                            for &item_id in item_ids.iter().rev() {
                                self.eval_work.push(EvalFrame::Node(item_id));
                            }
                        }
                        ExprNode::Call {
                            name_start,
                            name_end,
                            args_start,
                            args_len,
                        } => {
                            let name = ExprTree::slice_in(ctx.text, name_start, name_end);
                            let start_i = args_start as usize;
                            let end_i = start_i + (args_len as usize);
                            let arg_ids = ctx
                                .tree
                                .arg_lists
                                .get(start_i..end_i)
                                .ok_or_else(|| ComputeError::Parse {
                                    message: "invalid call arguments slice".to_owned(),
                                })?;
                            if name == "plot" {
                                let plot_val = self.eval_plot_call(
                                    ctx.fns, ctx.tree, ctx.text, arg_ids, ctx.locals,
                                )?;
                                self.eval_vals.push(plot_val);
                            } else {
                                self.eval_work.push(EvalFrame::Call {
                                    name_start,
                                    name_end,
                                    argc: arg_ids.len(),
                                });
                                for &arg_id in arg_ids.iter().rev() {
                                    self.eval_work.push(EvalFrame::Node(arg_id));
                                }
                            }
                        }
                    }
                }
                EvalFrame::Unary(op) => {
                    let val = self.pop_eval_val(val_base)?;
                    let res = self.eval_unary(op, val)?;
                    self.eval_vals.push(res);
                }
                EvalFrame::Binary(op) => {
                    let rhs = self.pop_eval_val(val_base)?;
                    let lhs = self.pop_eval_val(val_base)?;
                    let res = self.eval_binary(op, lhs, rhs)?;
                    self.eval_vals.push(res);
                }
                EvalFrame::Convert(target) => {
                    let val = self.pop_eval_val(val_base)?;
                    let res = self.eval_convert(val, target)?;
                    self.eval_vals.push(res);
                }
                EvalFrame::Range => {
                    let end = self.pop_eval_val(val_base)?;
                    let start = self.pop_eval_val(val_base)?;
                    let res = self.eval_range(start, end)?;
                    self.eval_vals.push(res);
                }
                EvalFrame::VectorLit(len) => {
                    let split = self.eval_vals.len().checked_sub(len).filter(|&s| s >= val_base).ok_or_else(
                        || ComputeError::Parse {
                            message: "vector literal stack underflow".to_owned(),
                        },
                    )?;
                    let items = self.eval_vals.split_off(split);
                    let res = self.eval_vector_lit(&items)?;
                    self.eval_vals.push(res);
                }
                EvalFrame::Call {
                    name_start,
                    name_end,
                    argc,
                } => {
                    let name = ExprTree::slice_in(ctx.text, name_start, name_end);
                    let res = match argc {
                        0 => self.eval_call_with_fns(ctx.fns, name, &[])?,
                        1 => {
                            let a0 = self.pop_eval_val(val_base)?;
                            self.eval_call_with_fns(ctx.fns, name, &[a0])?
                        }
                        2 => {
                            let a1 = self.pop_eval_val(val_base)?;
                            let a0 = self.pop_eval_val(val_base)?;
                            self.eval_call_with_fns(ctx.fns, name, &[a0, a1])?
                        }
                        3 => {
                            let a2 = self.pop_eval_val(val_base)?;
                            let a1 = self.pop_eval_val(val_base)?;
                            let a0 = self.pop_eval_val(val_base)?;
                            self.eval_call_with_fns(ctx.fns, name, &[a0, a1, a2])?
                        }
                        _ => {
                            let split = self
                                .eval_vals
                                .len()
                                .checked_sub(argc)
                                .filter(|&s| s >= val_base)
                                .ok_or_else(|| ComputeError::Parse {
                                    message: "call argument stack underflow".to_owned(),
                                })?;
                            let args = self.eval_vals.split_off(split);
                            self.eval_call_with_fns(ctx.fns, name, &args)?
                        }
                    };
                    self.eval_vals.push(res);
                }
            }
        }
        self.pop_eval_val(val_base)
    }

    #[inline]
    fn pop_eval_val(&mut self, val_base: usize) -> Result<Value, ComputeError> {
        if self.eval_vals.len() <= val_base {
            return Err(ComputeError::Parse {
                message: "evaluation value stack underflow".to_owned(),
            });
        }
        self.eval_vals.pop().ok_or_else(|| ComputeError::Parse {
            message: "evaluation value stack underflow".to_owned(),
        })
    }

    fn eval_convert(&mut self, val: Value, target: Unit) -> Result<Value, ComputeError> {
        match val {
            Value::Scalar(q) => Ok(Value::Scalar(q.convert_to(&target, Some(&self.fx))?)),
            Value::Vector(v) => Ok(Value::Vector(Arc::new(v.convert_to(
                &target,
                Some(&self.fx),
                &mut self.budget,
            )?))),
            other => Err(ComputeError::TypeMismatch {
                expected: "scalar or vector",
                got: other.type_name(),
            }),
        }
    }

    fn eval_range(&mut self, start: Value, end: Value) -> Result<Value, ComputeError> {
        let s = expect_quantity(&start)?;
        let e = expect_quantity(&end)?;
        let vec = Vector::range_inclusive(s, e, None, Some(&self.fx), &mut self.budget)?;
        Ok(Value::Vector(Arc::new(vec)))
    }

    fn eval_vector_lit(&mut self, items: &[Value]) -> Result<Value, ComputeError> {
        self.budget.memory.check_allocate(items.len())?;
        let mut qs = self.budget.memory.reserve_scratch_vec(items.len())?;
        for v in items {
            qs.push(expect_quantity(v)?);
        }
        let vec = Vector::from_quantities(&qs, Some(&self.fx), &mut self.budget)?;
        Ok(Value::Vector(Arc::new(vec)))
    }

    fn resolve_var(&self, name: &str, locals: &[(&str, &Value)]) -> Result<Value, ComputeError> {
        for &(k, v) in locals.iter().rev() {
            if k == name {
                return Ok(v.clone());
            }
        }
        if name == "prev" {
            return self
                .prev()
                .cloned()
                .ok_or_else(|| ComputeError::UndefinedVariable {
                    name: "prev".to_owned(),
                });
        }
        if let Some(val) = self.vars.get(name) {
            return Ok(val.clone());
        }
        match name {
            "pi" | "\u{03C0}" => Ok(Value::Scalar(Quantity::dec(Dec128::parse(PI_LITERAL)?))),
            "e" => Ok(Value::Scalar(Quantity::dec(Dec128::parse(E_LITERAL)?))),
            _ => Err(ComputeError::UndefinedVariable {
                name: name.to_owned(),
            }),
        }
    }

    fn eval_unary(&mut self, op: UnaryOp, val: Value) -> Result<Value, ComputeError> {
        match (op, val) {
            (UnaryOp::Pos, v @ (Value::Scalar(_) | Value::Vector(_))) => Ok(v),
            (UnaryOp::Neg, Value::Scalar(q)) => Ok(Value::Scalar(q.checked_neg()?)),
            (UnaryOp::Neg, Value::Vector(v)) => {
                Ok(Value::Vector(Arc::new(v.neg(&mut self.budget)?)))
            }
            (UnaryOp::BitNot, Value::Scalar(q)) => {
                let s = q.as_dimensionless_scalar()?;
                Ok(Value::Scalar(Quantity::scalar(s.bit_not()?)))
            }
            (_, other) => Err(ComputeError::TypeMismatch {
                expected: "scalar or vector",
                got: other.type_name(),
            }),
        }
    }

    fn eval_binary(&mut self, op: BinaryOp, lhs: Value, rhs: Value) -> Result<Value, ComputeError> {
        match (lhs, rhs) {
            (Value::Scalar(a), Value::Scalar(b)) => {
                // Fast path for bare dimensionless scalars (avoids unit-axis checks).
                if a.unit.is_bare_dimensionless() && b.unit.is_bare_dimensionless() {
                    let s = match op {
                        BinaryOp::Add => super::fast_scalar_add(a.value, b.value)?,
                        BinaryOp::Sub => super::fast_scalar_sub(a.value, b.value)?,
                        BinaryOp::Mul => super::fast_scalar_mul(a.value, b.value)?,
                        BinaryOp::Div => super::fast_scalar_div(a.value, b.value)?,
                        BinaryOp::Rem => a.value.checked_rem(b.value)?,
                        BinaryOp::Pow => super::fast_scalar_pow(a.value, b.value)?,
                        BinaryOp::BitAnd => a.value.bit_and(b.value)?,
                        BinaryOp::BitOr => a.value.bit_or(b.value)?,
                        BinaryOp::Shl => a.value.checked_shl(b.value)?,
                        BinaryOp::Shr => a.value.checked_shr(b.value)?,
                    };
                    return Ok(Value::Scalar(Quantity::scalar(s)));
                }
                let q = match op {
                    BinaryOp::Add => a.checked_add(&b, Some(&self.fx))?,
                    BinaryOp::Sub => a.checked_sub(&b, Some(&self.fx))?,
                    BinaryOp::Mul => a.checked_mul(&b)?,
                    BinaryOp::Div => a.checked_div(&b, Some(&self.fx))?,
                    BinaryOp::Rem => a.checked_rem(&b, Some(&self.fx))?,
                    BinaryOp::Pow => a.checked_pow(&b)?,
                    BinaryOp::BitAnd => Quantity::scalar(
                        a.as_dimensionless_scalar()?
                            .bit_and(b.as_dimensionless_scalar()?)?,
                    ),
                    BinaryOp::BitOr => Quantity::scalar(
                        a.as_dimensionless_scalar()?
                            .bit_or(b.as_dimensionless_scalar()?)?,
                    ),
                    BinaryOp::Shl => Quantity::scalar(
                        a.as_dimensionless_scalar()?
                            .checked_shl(b.as_dimensionless_scalar()?)?,
                    ),
                    BinaryOp::Shr => Quantity::scalar(
                        a.as_dimensionless_scalar()?
                            .checked_shr(b.as_dimensionless_scalar()?)?,
                    ),
                };
                Ok(Value::Scalar(q))
            }
            (Value::Vector(a), Value::Vector(b)) => {
                let v = match op {
                    BinaryOp::Add => a.add(&b, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Sub => a.sub(&b, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Mul => a.mul(&b, &mut self.budget)?,
                    BinaryOp::Div => a.div(&b, Some(&self.fx), &mut self.budget)?,
                    _ => {
                        return Err(ComputeError::DomainError {
                            message: "unsupported binary operator on two vectors".to_owned(),
                        });
                    }
                };
                Ok(Value::Vector(Arc::new(v)))
            }
            (Value::Vector(a), Value::Scalar(b)) => {
                let v = match op {
                    BinaryOp::Add => a.add_scalar(b, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Sub => a.sub_scalar(b, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Mul => a.mul_scalar(b, &mut self.budget)?,
                    BinaryOp::Div => a.div_scalar(b, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Pow => a.pow_scalar(b, &mut self.budget)?,
                    _ => {
                        return Err(ComputeError::DomainError {
                            message: "unsupported vector-scalar operator".to_owned(),
                        });
                    }
                };
                Ok(Value::Vector(Arc::new(v)))
            }
            (Value::Scalar(a), Value::Vector(b)) => {
                let v = match op {
                    BinaryOp::Add => b.add_scalar(a, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Sub => b.rsub_scalar(a, Some(&self.fx), &mut self.budget)?,
                    BinaryOp::Mul => b.mul_scalar(a, &mut self.budget)?,
                    BinaryOp::Div => b.rdiv_scalar(a, Some(&self.fx), &mut self.budget)?,
                    _ => {
                        return Err(ComputeError::DomainError {
                            message: "unsupported scalar-vector operator".to_owned(),
                        });
                    }
                };
                Ok(Value::Vector(Arc::new(v)))
            }
            (a, b) => Err(ComputeError::TypeMismatch {
                expected: "scalar or vector",
                got: if matches!(a, Value::Scalar(_) | Value::Vector(_)) {
                    b.type_name()
                } else {
                    a.type_name()
                },
            }),
        }
    }

    fn eval_plot_call(
        &mut self,
        fns: &FnRegistry,
        tree: &ExprTree,
        text: &str,
        arg_ids: &[ExprId],
        locals: &[(&str, &Value)],
    ) -> Result<Value, ComputeError> {
        if !(2..=3).contains(&arg_ids.len()) {
            return Err(ComputeError::ArityMismatch {
                name: "plot".to_owned(),
                expected: 2,
                got: arg_ids.len(),
            });
        }
        let target_id = arg_ids[0];
        let range_id = arg_ids[1];
        let samples = if let Some(&s_id) = arg_ids.get(2) {
            let s_val = self.eval_tree_node(fns, tree, text, s_id, locals)?;
            let n = expect_quantity(&s_val)?
                .as_dimensionless_scalar()?
                .to_i128_exact()?;
            usize::try_from(n).map_err(|_| ComputeError::DomainError {
                message: "plot sample count must be positive".to_owned(),
            })?
        } else {
            MAX_PLOT_SAMPLES
        };

        let range_node = tree
            .nodes
            .get(range_id.0 as usize)
            .copied()
            .ok_or_else(|| ComputeError::Parse {
                message: "invalid plot range node".to_owned(),
            })?;
        let (x_min, x_max) = match range_node {
            ExprNode::Range { start, end } => {
                let s = expect_quantity(&self.eval_tree_node(fns, tree, text, start, locals)?)?
                    .as_dimensionless_scalar()?
                    .to_finite_f64()?;
                let e = expect_quantity(&self.eval_tree_node(fns, tree, text, end, locals)?)?
                    .as_dimensionless_scalar()?
                    .to_finite_f64()?;
                (s, e)
            }
            _ => {
                return Err(ComputeError::Parse {
                    message: "plot second argument must be an interval 'a..b'".to_owned(),
                });
            }
        };

        let fn_ref_name: Option<String> = match tree.nodes.get(target_id.0 as usize).copied() {
            Some(ExprNode::Var { start, end }) => {
                let cand = ExprTree::slice_in(text, start, end);
                if cand != "x" && (fns.get(cand).is_some() || is_builtin_unary_math(cand)) {
                    Some(cand.to_owned())
                } else {
                    None
                }
            }
            _ => None,
        };

        let mut budget = self.budget;
        let dto_res = sample_plot(x_min, x_max, samples, &mut budget, |x_scalar, b| {
            self.budget = *b;
            let eval_res = if let Some(ref fname) = fn_ref_name {
                let arg = Value::Scalar(Quantity::scalar(x_scalar));
                self.eval_call_with_fns(fns, fname, &[arg])
            } else if locals.is_empty() {
                let x_val = Value::Scalar(Quantity::scalar(x_scalar));
                let sample_local = [("x", &x_val)];
                self.eval_tree_node(fns, tree, text, target_id, &sample_local)
            } else {
                let x_val = Value::Scalar(Quantity::scalar(x_scalar));
                let mut sample_locals: Vec<(&str, &Value)> = Vec::with_capacity(locals.len() + 1);
                sample_locals.extend_from_slice(locals);
                sample_locals.push(("x", &x_val));
                self.eval_tree_node(fns, tree, text, target_id, &sample_locals)
            };
            *b = self.budget;
            let val = eval_res?;
            expect_quantity(&val)
        });
        self.budget = budget;
        Ok(Value::Plot(Box::new(dto_res?)))
    }

    fn eval_call(&mut self, name: &str, args: &[Value]) -> Result<Value, ComputeError> {
        if let Some(fn_idx) = self.fns.get_index(name) {
            let fns = std::mem::take(&mut self.fns);
            let res = self.invoke_user_fn(&fns, fn_idx, name, args);
            self.fns = fns;
            return res;
        }
        self.eval_builtin_call(name, args)
    }

    fn eval_call_with_fns(
        &mut self,
        fns: &FnRegistry,
        name: &str,
        args: &[Value],
    ) -> Result<Value, ComputeError> {
        if let Some(fn_idx) = fns.get_index(name) {
            return self.invoke_user_fn(fns, fn_idx, name, args);
        }
        self.eval_builtin_call(name, args)
    }

    fn invoke_user_fn(
        &mut self,
        fns: &FnRegistry,
        fn_idx: usize,
        name: &str,
        args: &[Value],
    ) -> Result<Value, ComputeError> {
        let user_fn = fns.fns[fn_idx].as_ref();
        if args.len() != user_fn.params.len() {
            return Err(ComputeError::ArityMismatch {
                name: name.to_owned(),
                expected: user_fn.params.len(),
                got: args.len(),
            });
        }
        self.call_stack.push(fn_idx, name)?;
        let root = user_fn.body.root.ok_or_else(|| {
            self.call_stack.pop();
            ComputeError::Parse {
                message: format!("empty body for fn '{name}'"),
            }
        })?;

        let body_text = &user_fn.body.text;
        let result = match args.len() {
            0 => self.eval_tree_node(fns, &user_fn.body, body_text, root, &[]),
            1 => {
                let l = [(user_fn.params[0].as_str(), &args[0])];
                self.eval_tree_node(fns, &user_fn.body, body_text, root, &l)
            }
            2 => {
                let l = [
                    (user_fn.params[0].as_str(), &args[0]),
                    (user_fn.params[1].as_str(), &args[1]),
                ];
                self.eval_tree_node(fns, &user_fn.body, body_text, root, &l)
            }
            3 => {
                let l = [
                    (user_fn.params[0].as_str(), &args[0]),
                    (user_fn.params[1].as_str(), &args[1]),
                    (user_fn.params[2].as_str(), &args[2]),
                ];
                self.eval_tree_node(fns, &user_fn.body, body_text, root, &l)
            }
            _ => {
                let locals: Vec<(&str, &Value)> = user_fn
                    .params
                    .iter()
                    .zip(args.iter())
                    .map(|(p, v)| (p.as_str(), v))
                    .collect();
                self.eval_tree_node(fns, &user_fn.body, body_text, root, &locals)
            }
        };
        self.call_stack.pop();
        result
    }

    fn eval_builtin_call(&mut self, name: &str, args: &[Value]) -> Result<Value, ComputeError> {

        match name {
            "linspace" => {
                check_arity(name, 3, args.len())?;
                let start = expect_quantity(&args[0])?;
                let end = expect_quantity(&args[1])?;
                let count_i128 = expect_quantity(&args[2])?
                    .as_dimensionless_scalar()?
                    .to_i128_exact()?;
                let count = usize::try_from(count_i128).map_err(|_| ComputeError::DomainError {
                    message: "linspace count must be a non-negative integer".to_owned(),
                })?;
                let vec = Vector::linspace(start, end, count, Some(&self.fx), &mut self.budget)?;
                Ok(Value::Vector(Arc::new(vec)))
            }
            "count" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::count(v, &mut self.budget)?))
            }
            "sum" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::sum(v, &mut self.budget)?))
            }
            "mean" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::mean(v, &mut self.budget)?))
            }
            "min" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::min(v, &mut self.budget)?))
            }
            "max" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::max(v, &mut self.budget)?))
            }
            "median" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::median(v, &mut self.budget)?))
            }
            "p50" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::p50(v, &mut self.budget)?))
            }
            "p90" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::p90(v, &mut self.budget)?))
            }
            "p95" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::p95(v, &mut self.budget)?))
            }
            "p99" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::p99(v, &mut self.budget)?))
            }
            "percentile" => {
                check_arity(name, 2, args.len())?;
                let v = expect_vector(&args[0])?;
                let p = expect_quantity(&args[1])?
                    .as_dimensionless_scalar()?
                    .to_dec128()?;
                Ok(Value::Scalar(stats::percentile(v, p, &mut self.budget)?))
            }
            "var" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::var(v, &mut self.budget)?))
            }
            "var_sample" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::var_sample(v, &mut self.budget)?))
            }
            "stdev" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::stdev(v, &mut self.budget)?))
            }
            "stdev_sample" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Scalar(stats::stdev_sample(v, &mut self.budget)?))
            }
            "sort" => {
                check_arity(name, 1, args.len())?;
                let v = expect_vector(&args[0])?;
                Ok(Value::Vector(Arc::new(stats::sort(v, &mut self.budget)?)))
            }
            "hist" => {
                check_arity(name, 2, args.len())?;
                let v = expect_vector(&args[0])?;
                let bins_i128 = expect_quantity(&args[1])?
                    .as_dimensionless_scalar()?
                    .to_i128_exact()?;
                let bins = usize::try_from(bins_i128).map_err(|_| ComputeError::DomainError {
                    message: "histogram bin count must be positive".to_owned(),
                })?;
                Ok(Value::Hist(Box::new(build_histogram(
                    v,
                    bins,
                    &mut self.budget,
                )?)))
            }
            "sparkline" => {
                if !(1..=2).contains(&args.len()) {
                    return Err(ComputeError::ArityMismatch {
                        name: name.to_owned(),
                        expected: 1,
                        got: args.len(),
                    });
                }
                let v = expect_vector(&args[0])?;
                let buckets = if let Some(b_arg) = args.get(1) {
                    let b_i128 = expect_quantity(b_arg)?
                        .as_dimensionless_scalar()?
                        .to_i128_exact()?;
                    usize::try_from(b_i128).map_err(|_| ComputeError::DomainError {
                        message: "sparkline bucket count must be positive".to_owned(),
                    })?
                } else {
                    super::plot::MAX_SPARKLINE_BUCKETS
                };
                Ok(Value::Sparkline(Box::new(build_sparkline(
                    v,
                    buckets,
                    &mut self.budget,
                )?)))
            }
            "abs" => {
                check_arity(name, 1, args.len())?;
                let q = expect_quantity(&args[0])?;
                if q.unit.temp_kind().is_offset_point() {
                    return Err(ComputeError::UnitMismatch {
                        reason: format!(
                            "abs is undefined for absolute offset temperature '{}'; use Δ°C/Δ°F/K",
                            q.unit.symbol()
                        ),
                    });
                }
                let abs_val = match q.value {
                    Scalar::Dec(d) if d < Dec128::zero() => Scalar::Dec(d.checked_neg()?),
                    Scalar::Int(v, h) if v < 0 => Scalar::Int(
                        v.checked_neg()
                            .ok_or(crate::core::number::NumberError::Overflow)?,
                        h,
                    ),
                    Scalar::Float(f) if f < FiniteF64::ZERO => Scalar::Float(f.checked_neg()),
                    other => other,
                };
                Ok(Value::Scalar(Quantity::new(abs_val, q.unit)))
            }
            "round" => {
                if !(1..=2).contains(&args.len()) {
                    return Err(ComputeError::ArityMismatch {
                        name: name.to_owned(),
                        expected: 1,
                        got: args.len(),
                    });
                }
                let q = expect_quantity(&args[0])?;
                let dp = if let Some(dp_arg) = args.get(1) {
                    let dp_i = expect_quantity(dp_arg)?
                        .as_dimensionless_scalar()?
                        .to_i128_exact()?;
                    let dp_u8 = u8::try_from(dp_i).map_err(|_| ComputeError::DomainError {
                        message: "round decimals must be in 0..=28".to_owned(),
                    })?;
                    if dp_u8 > MAX_SCALE {
                        return Err(ComputeError::DomainError {
                            message: "round decimals must be in 0..=28".to_owned(),
                        });
                    }
                    dp_u8
                } else {
                    0
                };
                let d = match q.value {
                    Scalar::Float(f) => Dec128::parse(&f.to_string())?,
                    other => other.to_dec128()?,
                };
                Ok(Value::Scalar(Quantity::new(
                    Scalar::Dec(d.round_dp(dp)),
                    q.unit,
                )))
            }
            "sqrt" => {
                check_arity(name, 1, args.len())?;
                match &args[0] {
                    Value::Scalar(q) => Ok(Value::Scalar(q.sqrt()?)),
                    Value::Vector(v) => Ok(Value::Vector(Arc::new(
                        v.map_dimensionless_unary(&mut self.budget, Scalar::sqrt)?,
                    ))),
                    other => Err(ComputeError::TypeMismatch {
                        expected: "scalar or vector",
                        got: other.type_name(),
                    }),
                }
            }
            "atan2" => {
                check_arity(name, 2, args.len())?;
                let y = expect_quantity(&args[0])?.as_dimensionless_scalar()?;
                let x = expect_quantity(&args[1])?.as_dimensionless_scalar()?;
                Ok(Value::Scalar(Quantity::scalar(y.atan2(x)?)))
            }
            "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "exp" | "ln" | "log10" | "log2"
            | "gamma" => {
                check_arity(name, 1, args.len())?;
                let op: fn(Scalar) -> Result<Scalar, crate::core::number::NumberError> = match name
                {
                    "sin" => Scalar::sin,
                    "cos" => Scalar::cos,
                    "tan" => Scalar::tan,
                    "asin" => Scalar::asin,
                    "acos" => Scalar::acos,
                    "atan" => Scalar::atan,
                    "exp" => Scalar::exp,
                    "ln" => Scalar::ln,
                    "log10" => Scalar::log10,
                    "log2" => Scalar::log2,
                    _ => Scalar::gamma,
                };
                match &args[0] {
                    Value::Scalar(q) => {
                        let s = q.as_dimensionless_scalar()?;
                        Ok(Value::Scalar(Quantity::scalar(op(s)?)))
                    }
                    Value::Vector(v) => Ok(Value::Vector(Arc::new(
                        v.map_dimensionless_unary(&mut self.budget, op)?,
                    ))),
                    other => Err(ComputeError::TypeMismatch {
                        expected: "scalar or vector",
                        got: other.type_name(),
                    }),
                }
            }
            _ => Err(ComputeError::UnknownFunction {
                name: name.to_owned(),
            }),
        }
    }
}

fn is_builtin_unary_math(name: &str) -> bool {
    matches!(
        name,
        "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "exp"
            | "ln"
            | "log10"
            | "log2"
            | "sqrt"
            | "gamma"
            | "abs"
    )
}

fn check_arity(name: &str, expected: usize, got: usize) -> Result<(), ComputeError> {
    if expected != got {
        return Err(ComputeError::ArityMismatch {
            name: name.to_owned(),
            expected,
            got,
        });
    }
    Ok(())
}

fn expect_quantity(val: &Value) -> Result<Quantity, ComputeError> {
    match val {
        Value::Scalar(q) => Ok(*q),
        other => Err(ComputeError::TypeMismatch {
            expected: "scalar",
            got: other.type_name(),
        }),
    }
}

fn expect_vector(val: &Value) -> Result<&Vector, ComputeError> {
    match val {
        Value::Vector(v) => Ok(v.as_ref()),
        other => Err(ComputeError::TypeMismatch {
            expected: "vector",
            got: other.type_name(),
        }),
    }
}

/// Parses a `fn name(p1, p2) = expr` definition into a [`UserFn`].
pub fn parse_fn_def(input: &str, ctx: &UnitContext) -> Result<UserFn, ComputeError> {
    let rest = strip_keyword(input.trim(), "fn").ok_or_else(|| ComputeError::Parse {
        message: "expected 'fn name(params) = expr'".to_owned(),
    })?;
    let open_paren = rest.find('(').ok_or_else(|| ComputeError::Parse {
        message: "expected '(' in function definition".to_owned(),
    })?;
    let close_paren = rest[open_paren + 1..]
        .find(')')
        .map(|off| open_paren + 1 + off)
        .ok_or_else(|| ComputeError::Parse {
            message: "expected ')' in function definition".to_owned(),
        })?;
    let name = rest[..open_paren].trim().to_owned();
    let params_raw = rest[open_paren + 1..close_paren].trim();
    let mut params = Vec::new();
    if !params_raw.is_empty() {
        for part in params_raw.split(',') {
            params.push(part.trim().to_owned());
        }
    }
    let after = rest[close_paren + 1..].trim();
    let body_src = after.strip_prefix('=').ok_or_else(|| ComputeError::Parse {
        message: "expected '=' in function definition".to_owned(),
    })?;
    let body = parse_expr(body_src.trim(), ctx)?;
    Ok(UserFn { name, params, body })
}

/// Parses a compute expression string into an owned [`ExprTree`].
pub fn parse_expr(input: &str, ctx: &UnitContext) -> Result<ExprTree, ComputeError> {
    let mut tree = ExprTree::default();
    let trimmed = input.trim();
    parse_expr_into_borrowed(trimmed, ctx, &mut tree)?;
    tree.text.push_str(trimmed);
    Ok(tree)
}

/// Zero-cost compile-time strategy unifying AST construction (`AstBuilder`) and single-pass
/// direct evaluation (`DirectEval`) over one single Pratt parser implementation.
trait ExprBuilder {
    type Output;

    fn literal(&mut self, q: Quantity) -> Result<Self::Output, ComputeError>;
    fn var(&mut self, name: &str, start: u32, end: u32) -> Result<Self::Output, ComputeError>;
    fn unary(&mut self, op: UnaryOp, val: Self::Output) -> Result<Self::Output, ComputeError>;
    fn binary(
        &mut self,
        op: BinaryOp,
        lhs: Self::Output,
        rhs: Self::Output,
    ) -> Result<Self::Output, ComputeError>;
    fn convert(&mut self, val: Self::Output, target: Unit) -> Result<Self::Output, ComputeError>;
    fn range(
        &mut self,
        start: Self::Output,
        end: Self::Output,
    ) -> Result<Self::Output, ComputeError>;
    fn vector_lit(&mut self, items: Vec<Self::Output>) -> Result<Self::Output, ComputeError>;
    fn call0(&mut self, name: &str, start: u32, end: u32) -> Result<Self::Output, ComputeError>;
    fn call1(
        &mut self,
        name: &str,
        start: u32,
        end: u32,
        a0: Self::Output,
    ) -> Result<Self::Output, ComputeError>;
    fn call2(
        &mut self,
        name: &str,
        start: u32,
        end: u32,
        a0: Self::Output,
        a1: Self::Output,
    ) -> Result<Self::Output, ComputeError>;
    fn call3(
        &mut self,
        name: &str,
        start: u32,
        end: u32,
        a0: Self::Output,
        a1: Self::Output,
        a2: Self::Output,
    ) -> Result<Self::Output, ComputeError>;
    fn call_many(
        &mut self,
        name: &str,
        start: u32,
        end: u32,
        args: Vec<Self::Output>,
    ) -> Result<Self::Output, ComputeError>;
}

struct AstBuilder<'t> {
    tree: &'t mut ExprTree,
}

impl AstBuilder<'_> {
    fn push_call(&mut self, start: u32, end: u32, args: &[ExprId]) -> ExprId {
        let (args_start, args_len) = self.tree.push_arg_list(args);
        self.tree.push_node(ExprNode::Call {
            name_start: start,
            name_end: end,
            args_start,
            args_len,
        })
    }
}

impl ExprBuilder for AstBuilder<'_> {
    type Output = ExprId;

    #[inline]
    fn literal(&mut self, q: Quantity) -> Result<ExprId, ComputeError> {
        Ok(self.tree.push_literal(q))
    }

    #[inline]
    fn var(&mut self, _name: &str, start: u32, end: u32) -> Result<ExprId, ComputeError> {
        Ok(self.tree.push_node(ExprNode::Var { start, end }))
    }

    #[inline]
    fn unary(&mut self, op: UnaryOp, expr: ExprId) -> Result<ExprId, ComputeError> {
        Ok(self.tree.push_node(ExprNode::Unary { op, expr }))
    }

    #[inline]
    fn binary(&mut self, op: BinaryOp, lhs: ExprId, rhs: ExprId) -> Result<ExprId, ComputeError> {
        Ok(self.tree.push_node(ExprNode::Binary { op, lhs, rhs }))
    }

    #[inline]
    fn convert(&mut self, expr: ExprId, target: Unit) -> Result<ExprId, ComputeError> {
        Ok(self.tree.push_convert(expr, target))
    }

    #[inline]
    fn range(&mut self, start: ExprId, end: ExprId) -> Result<ExprId, ComputeError> {
        Ok(self.tree.push_node(ExprNode::Range { start, end }))
    }

    fn vector_lit(&mut self, items: Vec<ExprId>) -> Result<ExprId, ComputeError> {
        let (items_start, items_len) = self.tree.push_arg_list(&items);
        Ok(self.tree.push_node(ExprNode::VectorLit {
            items_start,
            items_len,
        }))
    }

    fn call0(&mut self, _name: &str, start: u32, end: u32) -> Result<ExprId, ComputeError> {
        Ok(self.push_call(start, end, &[]))
    }

    fn call1(
        &mut self,
        _name: &str,
        start: u32,
        end: u32,
        a0: ExprId,
    ) -> Result<ExprId, ComputeError> {
        Ok(self.push_call(start, end, &[a0]))
    }

    fn call2(
        &mut self,
        _name: &str,
        start: u32,
        end: u32,
        a0: ExprId,
        a1: ExprId,
    ) -> Result<ExprId, ComputeError> {
        Ok(self.push_call(start, end, &[a0, a1]))
    }

    fn call3(
        &mut self,
        _name: &str,
        start: u32,
        end: u32,
        a0: ExprId,
        a1: ExprId,
        a2: ExprId,
    ) -> Result<ExprId, ComputeError> {
        Ok(self.push_call(start, end, &[a0, a1, a2]))
    }

    fn call_many(
        &mut self,
        _name: &str,
        start: u32,
        end: u32,
        args: Vec<ExprId>,
    ) -> Result<ExprId, ComputeError> {
        Ok(self.push_call(start, end, &args))
    }
}

struct DirectEval<'e> {
    env: &'e mut ComputeEnv,
}

impl ExprBuilder for DirectEval<'_> {
    type Output = Value;

    #[inline]
    fn literal(&mut self, q: Quantity) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        Ok(Value::Scalar(q))
    }

    #[inline]
    fn var(&mut self, name: &str, _start: u32, _end: u32) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.resolve_var(name, &[])
    }

    #[inline]
    fn unary(&mut self, op: UnaryOp, val: Value) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_unary(op, val)
    }

    #[inline]
    fn binary(&mut self, op: BinaryOp, lhs: Value, rhs: Value) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_binary(op, lhs, rhs)
    }

    #[inline]
    fn convert(&mut self, val: Value, target: Unit) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_convert(val, target)
    }

    #[inline]
    fn range(&mut self, start: Value, end: Value) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_range(start, end)
    }

    fn vector_lit(&mut self, items: Vec<Value>) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_vector_lit(&items)
    }

    #[inline]
    fn call0(&mut self, name: &str, _start: u32, _end: u32) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_call(name, &[])
    }

    #[inline]
    fn call1(
        &mut self,
        name: &str,
        _start: u32,
        _end: u32,
        a0: Value,
    ) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_call(name, &[a0])
    }

    #[inline]
    fn call2(
        &mut self,
        name: &str,
        _start: u32,
        _end: u32,
        a0: Value,
        a1: Value,
    ) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_call(name, &[a0, a1])
    }

    #[inline]
    fn call3(
        &mut self,
        name: &str,
        _start: u32,
        _end: u32,
        a0: Value,
        a1: Value,
        a2: Value,
    ) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_call(name, &[a0, a1, a2])
    }

    fn call_many(
        &mut self,
        name: &str,
        _start: u32,
        _end: u32,
        args: Vec<Value>,
    ) -> Result<Value, ComputeError> {
        self.env.budget.steps.charge_one()?;
        self.env.eval_call(name, &args)
    }
}

fn parse_with_builder<B: ExprBuilder>(
    trimmed: &str,
    ctx: &UnitContext,
    builder: &mut B,
) -> Result<B::Output, ComputeError> {
    if trimmed.is_empty() {
        return Err(ComputeError::Parse {
            message: "empty expression".to_owned(),
        });
    }
    let mut parser = Parser {
        src: trimmed,
        bytes: trimmed.as_bytes(),
        pos: 0,
        ctx,
        builder,
    };
    let root = parser.parse_bp(0, 0)?;
    parser.skip_ws();
    if parser.pos < parser.bytes.len() {
        return Err(ComputeError::Parse {
            message: format!(
                "unexpected trailing token near '{}'",
                &parser.src[parser.pos..]
            ),
        });
    }
    Ok(root)
}

fn parse_expr_into_borrowed(
    trimmed: &str,
    ctx: &UnitContext,
    tree: &mut ExprTree,
) -> Result<(), ComputeError> {
    tree.clear();
    let mut sink = AstBuilder { tree };
    let root = parse_with_builder(trimmed, ctx, &mut sink)?;
    sink.tree.root = Some(root);
    Ok(())
}

struct Parser<'a, 'b, B: ExprBuilder> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    ctx: &'a UnitContext,
    builder: &'b mut B,
}

impl<'a, 'b, B: ExprBuilder> Parser<'a, 'b, B> {
    #[inline]
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    #[inline]
    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b' ' || b == b'\t' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    #[inline]
    fn eat_byte(&mut self, target: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&target) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    #[inline]
    fn eat_str(&mut self, lit: &str) -> bool {
        if self.rest().starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    #[inline]
    fn eat_keyword(&mut self, kw: &str) -> bool {
        let r = self.rest();
        if let Some(after) = r.strip_prefix(kw) {
            let boundary = after
                .as_bytes()
                .first()
                .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'));
            if boundary {
                self.pos += kw.len();
                return true;
            }
        }
        false
    }

    /// Single-loop Pratt expression parser (eliminates 9 redundant recursive descent frames/atom).
    fn parse_bp(&mut self, min_bp: u8, depth: usize) -> Result<B::Output, ComputeError> {
        let mut lhs = self.parse_prefix(depth)?;
        loop {
            self.skip_ws();
            let Some(b) = self.peek_byte() else {
                break;
            };
            match b {
                b'i' if min_bp <= 1 && self.eat_keyword("in") => {
                    self.skip_ws();
                    let unit_str = self.read_target_unit_str()?;
                    let target = Unit::parse(unit_str, self.ctx)?;
                    lhs = self.builder.convert(lhs, target)?;
                    continue;
                }
                b'.' if min_bp <= 3 && self.eat_str("..") => {
                    let rhs = self.parse_bp(5, depth)?;
                    lhs = self.builder.range(lhs, rhs)?;
                    continue;
                }
                b'|' if min_bp <= 5 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(6, depth)?;
                    lhs = self.builder.binary(BinaryOp::BitOr, lhs, rhs)?;
                    continue;
                }
                b'&' if min_bp <= 7 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(8, depth)?;
                    lhs = self.builder.binary(BinaryOp::BitAnd, lhs, rhs)?;
                    continue;
                }
                b'<' if min_bp <= 9 && self.eat_str("<<") => {
                    let rhs = self.parse_bp(10, depth)?;
                    lhs = self.builder.binary(BinaryOp::Shl, lhs, rhs)?;
                    continue;
                }
                b'>' if min_bp <= 9 && self.eat_str(">>") => {
                    let rhs = self.parse_bp(10, depth)?;
                    lhs = self.builder.binary(BinaryOp::Shr, lhs, rhs)?;
                    continue;
                }
                b'+' if min_bp <= 11 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(12, depth)?;
                    lhs = self.builder.binary(BinaryOp::Add, lhs, rhs)?;
                    continue;
                }
                b'-' if min_bp <= 11 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(12, depth)?;
                    lhs = self.builder.binary(BinaryOp::Sub, lhs, rhs)?;
                    continue;
                }
                b'*' if min_bp <= 13 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(14, depth)?;
                    lhs = self.builder.binary(BinaryOp::Mul, lhs, rhs)?;
                    continue;
                }
                b'/' if min_bp <= 13 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(14, depth)?;
                    lhs = self.builder.binary(BinaryOp::Div, lhs, rhs)?;
                    continue;
                }
                b'%' if min_bp <= 13 => {
                    self.pos += 1;
                    let rhs = self.parse_bp(14, depth)?;
                    lhs = self.builder.binary(BinaryOp::Rem, lhs, rhs)?;
                    continue;
                }
                b'^' if min_bp <= 16 => {
                    if depth >= MAX_EXPR_DEPTH {
                        return Err(ComputeError::ExprDepthExceeded {
                            max_depth: MAX_EXPR_DEPTH,
                        });
                    }
                    self.pos += 1;
                    let rhs = self.parse_bp(15, depth + 1)?;
                    lhs = self.builder.binary(BinaryOp::Pow, lhs, rhs)?;
                    continue;
                }
                b if b >= 0x80 => {
                    if min_bp <= 11 && self.eat_str("\u{2212}") {
                        let rhs = self.parse_bp(12, depth)?;
                        lhs = self.builder.binary(BinaryOp::Sub, lhs, rhs)?;
                        continue;
                    }
                    if min_bp <= 13 && self.eat_str("\u{00D7}") {
                        let rhs = self.parse_bp(14, depth)?;
                        lhs = self.builder.binary(BinaryOp::Mul, lhs, rhs)?;
                        continue;
                    }
                    if min_bp <= 13 && self.eat_str("\u{00F7}") {
                        let rhs = self.parse_bp(14, depth)?;
                        lhs = self.builder.binary(BinaryOp::Div, lhs, rhs)?;
                        continue;
                    }
                    break;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_prefix(&mut self, depth: usize) -> Result<B::Output, ComputeError> {
        self.skip_ws();
        let is_neg = if self.eat_byte(b'-') {
            true
        } else {
            self.peek_byte().is_some_and(|b| b >= 0x80) && self.eat_str("\u{2212}")
        };
        if is_neg {
            let after_sign = self.pos;
            // Fold leading `-` into a numeric literal (`-40°C`, `-5`) when not followed by `^`,
            // preserving `-2^2 == -(2^2)` while keeping `-(20°C)` rejected as offset negation.
            if let Some(next_b) = self.peek_byte() {
                if next_b.is_ascii_digit()
                    || (next_b == b'.'
                        && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit))
                {
                    let scalar = self.parse_number_scalar()?;
                    let unit = self.try_parse_unit_suffix()?;
                    let after_lit = self.pos;
                    self.skip_ws();
                    if self.peek_byte() != Some(b'^') {
                        self.pos = after_lit;
                        return self
                            .builder
                            .literal(Quantity::new(scalar.checked_neg()?, unit));
                    }
                    self.pos = after_sign;
                }
            }
            if depth >= MAX_EXPR_DEPTH {
                return Err(ComputeError::ExprDepthExceeded {
                    max_depth: MAX_EXPR_DEPTH,
                });
            }
            let expr = self.parse_bp(15, depth + 1)?;
            return self.builder.unary(UnaryOp::Neg, expr);
        }

        let op = match self.peek_byte() {
            Some(b'+') => {
                self.pos += 1;
                Some(UnaryOp::Pos)
            }
            Some(b'~') => {
                self.pos += 1;
                Some(UnaryOp::BitNot)
            }
            _ => None,
        };
        if let Some(op) = op {
            if depth >= MAX_EXPR_DEPTH {
                return Err(ComputeError::ExprDepthExceeded {
                    max_depth: MAX_EXPR_DEPTH,
                });
            }
            let expr = self.parse_bp(15, depth + 1)?;
            return self.builder.unary(op, expr);
        }
        self.parse_primary(depth)
    }

    fn read_target_unit_str(&mut self) -> Result<&'a str, ComputeError> {
        let start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b == b'-' && self.pos > start && self.bytes[self.pos - 1] == b'^' {
                self.pos += 1;
                continue;
            }
            if matches!(b, b')' | b',' | b']' | b'+' | b'-' | b' ' | b'\t') {
                break;
            }
            if b < 0x80 {
                self.pos += 1;
            } else if let Some(ch) = self.peek_char() {
                if ch == '\u{2212}' {
                    break;
                }
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        if raw.is_empty() {
            return Err(ComputeError::Parse {
                message: "expected target unit after 'in'".to_owned(),
            });
        }
        Ok(raw)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<B::Output, ComputeError> {
        self.skip_ws();
        let Some(first_b) = self.peek_byte() else {
            return Err(ComputeError::Parse {
                message: "unexpected end of expression".to_owned(),
            });
        };

        if first_b.is_ascii_digit()
            || (first_b == b'.' && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit))
        {
            let scalar = self.parse_number_scalar()?;
            let unit = self.try_parse_unit_suffix()?;
            return self.builder.literal(Quantity::new(scalar, unit));
        }

        if first_b == b'(' {
            if depth >= MAX_EXPR_DEPTH {
                return Err(ComputeError::ExprDepthExceeded {
                    max_depth: MAX_EXPR_DEPTH,
                });
            }
            self.pos += 1;
            let inner = self.parse_bp(0, depth + 1)?;
            self.skip_ws();
            if !self.eat_byte(b')') {
                return Err(ComputeError::Parse {
                    message: "expected closing ')'".to_owned(),
                });
            }
            return Ok(inner);
        }

        if first_b == b'[' {
            if depth >= MAX_EXPR_DEPTH {
                return Err(ComputeError::ExprDepthExceeded {
                    max_depth: MAX_EXPR_DEPTH,
                });
            }
            self.pos += 1;
            let mut items = Vec::new();
            self.skip_ws();
            if !self.eat_byte(b']') {
                loop {
                    if items.len() >= MAX_VECTOR_LEN {
                        return Err(ComputeError::MemoryBudgetExceeded {
                            kind: MemoryBudgetKind::VectorLength,
                            requested: items.len() + 1,
                            used: 0,
                            limit: MAX_VECTOR_LEN,
                        });
                    }
                    items.push(self.parse_bp(0, depth + 1)?);
                    self.skip_ws();
                    if self.eat_byte(b',') {
                        continue;
                    }
                    if self.eat_byte(b']') {
                        break;
                    }
                    return Err(ComputeError::Parse {
                        message: "expected ',' or ']' in vector literal".to_owned(),
                    });
                }
            }
            return self.builder.vector_lit(items);
        }

        if first_b.is_ascii_alphabetic() || first_b == b'_' {
            let start = self.pos;
            self.pos += 1;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b.is_ascii_alphanumeric() || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            let end = self.pos;
            if end - start > MAX_IDENT_LEN {
                return Err(ComputeError::Parse {
                    message: format!("identifier exceeds MAX_IDENT_LEN ({MAX_IDENT_LEN})"),
                });
            }
            let name = &self.src[start..end];

            let after_ident = self.pos;
            self.skip_ws();
            if self.eat_byte(b'(') {
                if depth >= MAX_EXPR_DEPTH {
                    return Err(ComputeError::ExprDepthExceeded {
                        max_depth: MAX_EXPR_DEPTH,
                    });
                }
                self.skip_ws();
                if self.eat_byte(b')') {
                    return self.builder.call0(name, start as u32, end as u32);
                }
                let a0 = self.parse_bp(0, depth + 1)?;
                self.skip_ws();
                if self.eat_byte(b')') {
                    return self.builder.call1(name, start as u32, end as u32, a0);
                }
                if !self.eat_byte(b',') {
                    return Err(ComputeError::Parse {
                        message: "expected ',' or ')' in function call".to_owned(),
                    });
                }
                let a1 = self.parse_bp(0, depth + 1)?;
                self.skip_ws();
                if self.eat_byte(b')') {
                    return self.builder.call2(name, start as u32, end as u32, a0, a1);
                }
                if !self.eat_byte(b',') {
                    return Err(ComputeError::Parse {
                        message: "expected ',' or ')' in function call".to_owned(),
                    });
                }
                let a2 = self.parse_bp(0, depth + 1)?;
                self.skip_ws();
                if self.eat_byte(b')') {
                    return self
                        .builder
                        .call3(name, start as u32, end as u32, a0, a1, a2);
                }
                if !self.eat_byte(b',') {
                    return Err(ComputeError::Parse {
                        message: "expected ',' or ')' in function call".to_owned(),
                    });
                }
                let mut many = vec![a0, a1, a2];
                loop {
                    many.push(self.parse_bp(0, depth + 1)?);
                    self.skip_ws();
                    if self.eat_byte(b',') {
                        continue;
                    }
                    if self.eat_byte(b')') {
                        break;
                    }
                    return Err(ComputeError::Parse {
                        message: "expected ',' or ')' in function call".to_owned(),
                    });
                }
                return self.builder.call_many(name, start as u32, end as u32, many);
            }
            self.pos = after_ident;
            return self.builder.var(name, start as u32, end as u32);
        }

        let Some(ch) = self.peek_char() else {
            return Err(ComputeError::Parse {
                message: "unexpected end of expression".to_owned(),
            });
        };
        if ch == '\u{03C0}' {
            let start = self.pos;
            self.pos += ch.len_utf8();
            return self
                .builder
                .var(&self.src[start..self.pos], start as u32, self.pos as u32);
        }
        if let Some(cur) = match ch {
            '$' => Some(CurrencyCode::USD),
            '€' => Some(CurrencyCode::EUR),
            '£' => Some(CurrencyCode::GBP),
            '¥' => Some(CurrencyCode::JPY),
            _ => None,
        } {
            self.pos += ch.len_utf8();
            let scalar = self.parse_number_scalar()?;
            return self
                .builder
                .literal(Quantity::new(scalar, Unit::from_currency(cur)));
        }

        Err(ComputeError::Parse {
            message: format!("unexpected character U+{:04X}", ch as u32),
        })
    }

    fn parse_number_scalar(&mut self) -> Result<Scalar, ComputeError> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'0') {
            if let Some(&prefix) = self.bytes.get(self.pos + 1) {
                if matches!(prefix, b'x' | b'X' | b'b' | b'B' | b'o' | b'O') {
                    self.pos += 2;
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if b.is_ascii_hexdigit() || b == b'_' {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    let (val, hint) = parse_int_radix(&self.src[start..self.pos])?;
                    return Ok(Scalar::Int(val, hint));
                }
            }
        }

        // Fast inline decimal accumulator for standard <= 18-digit decimals/integers (zero scan overhead).
        let mut saw_dot = false;
        let mut saw_underscore = false;
        let mut digits = 0usize;
        let mut frac_digits = 0u8;
        let mut acc: i128 = 0;

        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                if digits < 18 {
                    acc = acc * 10 + i128::from(b - b'0');
                }
                digits += 1;
                if saw_dot {
                    frac_digits = frac_digits.saturating_add(1);
                }
                self.pos += 1;
            } else if b == b'_' {
                saw_underscore = true;
                self.pos += 1;
            } else if b == b'.' && !saw_dot && self.bytes.get(self.pos + 1) != Some(&b'.') {
                saw_dot = true;
                self.pos += 1;
            } else {
                break;
            }
        }

        let mut saw_exp = false;
        if let Some(&b) = self.bytes.get(self.pos) {
            if b == b'e' || b == b'E' {
                let mut probe = self.pos + 1;
                if matches!(self.bytes.get(probe), Some(b'+' | b'-')) {
                    probe += 1;
                }
                if self.bytes.get(probe).is_some_and(u8::is_ascii_digit) {
                    saw_exp = true;
                    self.pos = probe + 1;
                    while let Some(&d) = self.bytes.get(self.pos) {
                        if d.is_ascii_digit() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        if !saw_exp && !saw_underscore && digits > 0 && digits <= 18 {
            if !saw_dot {
                return Ok(Scalar::Dec(Dec128::from_i128(acc)));
            }
            return Ok(Scalar::Dec(super::fast_dec_from_parts(acc, frac_digits)?));
        }

        let dec = Dec128::parse(&self.src[start..self.pos])?;
        Ok(Scalar::Dec(dec))
    }

    fn try_parse_unit_suffix(&mut self) -> Result<Unit, ComputeError> {
        let saved = self.pos;
        match self.peek_byte() {
            None => return Ok(Unit::NONE),
            // Postfix `%` immediately adjacent to a number (`15%`, `0.5%`) is always Unit("%").
            Some(b'%') => {
                self.pos += 1;
                return Unit::parse("%", self.ctx);
            }
            Some(b',' | b')' | b']' | b'+' | b'-' | b'*' | b'/' | b'^' | b'.' | b'|' | b'&' | b'<' | b'>') => {
                return Ok(Unit::NONE);
            }
            _ => {}
        }

        self.skip_ws();
        let Some(first_b) = self.peek_byte() else {
            self.pos = saved;
            return Ok(Unit::NONE);
        };
        if matches!(
            first_b,
            b',' | b')' | b']' | b'+' | b'-' | b'*' | b'/' | b'^' | b'.' | b'|' | b'&' | b'<' | b'>' | b'%'
        ) {
            self.pos = saved;
            return Ok(Unit::NONE);
        }

        // Keyword `in` is the conversion operator unless followed by another `in` (`12 in in ft`)
        // or a non-unit delimiter/operator/EOF (`12 in + 1 ft`, `12 in`), in which case it is inches.
        if first_b == b'i' && self.eat_keyword("in") {
            let after_in = self.pos;
            self.skip_ws();
            let is_inch_unit = match self.peek_byte() {
                None => true,
                Some(
                    b',' | b')' | b']' | b'+' | b'-' | b'*' | b'/' | b'^' | b'.' | b'|' | b'&'
                    | b'<' | b'>' | b'%',
                ) => true,
                Some(b'i') => self.eat_keyword("in"),
                _ => false,
            };
            if is_inch_unit {
                self.pos = after_in;
                return Unit::parse("in", self.ctx);
            }
            self.pos = saved;
            return Ok(Unit::NONE);
        }

        let unit_start = self.pos;
        if first_b < 0x80 {
            if !(first_b.is_ascii_alphabetic() || first_b == b'$') {
                self.pos = saved;
                return Ok(Unit::NONE);
            }
        } else {
            let Some(first_ch) = self.peek_char() else {
                self.pos = saved;
                return Ok(Unit::NONE);
            };
            if !matches!(first_ch, '°' | 'Δ' | 'µ' | 'μ' | '€' | '£' | '¥') {
                self.pos = saved;
                return Ok(Unit::NONE);
            }
        }

        while let Some(b) = self.peek_byte() {
            if b < 0x80 {
                if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                    self.pos += 1;
                } else {
                    break;
                }
            } else if let Some(ch) = self.peek_char() {
                if matches!(ch, '°' | 'Δ' | 'µ' | 'μ' | '€' | '£' | '¥') {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let first_atom_end = self.pos;

        loop {
            let before_ext = self.pos;
            if self.eat_byte(b'^') {
                let _ = self.eat_byte(b'-');
                let digits_start = self.pos;
                while let Some(&b) = self.bytes.get(self.pos) {
                    if b.is_ascii_digit() {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.pos == digits_start {
                    self.pos = before_ext;
                    break;
                }
                continue;
            }
            if self.eat_byte(b'/') {
                let atom_start = self.pos;
                if let Some(b) = self.peek_byte() {
                    let starts_atom = if b < 0x80 {
                        b.is_ascii_alphabetic()
                    } else {
                        self.peek_char()
                            .is_some_and(|ch| matches!(ch, '°' | 'Δ' | 'µ' | 'μ'))
                    };
                    if starts_atom {
                        while let Some(nb) = self.peek_byte() {
                            if nb < 0x80 {
                                if nb.is_ascii_alphanumeric() {
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            } else if let Some(ch) = self.peek_char() {
                                if matches!(ch, '°' | 'Δ' | 'µ' | 'μ') {
                                    self.pos += ch.len_utf8();
                                } else {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                        if self.pos > atom_start {
                            continue;
                        }
                    }
                }
                self.pos = before_ext;
                break;
            }
            break;
        }

        let candidate = &self.src[unit_start..self.pos];
        match Unit::parse(candidate, self.ctx) {
            Ok(unit) => Ok(unit),
            Err(err @ ComputeError::UnitMismatch { .. }) => Err(err),
            Err(_) => {
                // Fall back to the first unit atom so `100 m/x` (variable `x`) parses as `(100 m) / x`.
                if self.pos > first_atom_end {
                    let first_cand = &self.src[unit_start..first_atom_end];
                    if let Ok(unit) = Unit::parse(first_cand, self.ctx) {
                        self.pos = first_atom_end;
                        return Ok(unit);
                    }
                }
                self.pos = saved;
                Ok(Unit::NONE)
            }
        }
    }
}

/// Single-pass line scanner finding optional inline `//` comment end and first assignment `=`.
#[inline]
fn scan_line_comment_and_eq(line: &str) -> (&str, Option<usize>) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut eq_pos = None;
    let mut end = len;
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            end = i;
            break;
        }
        if b == b'=' && eq_pos.is_none() {
            if bytes.get(i + 1) != Some(&b'=') {
                eq_pos = Some(i);
            } else {
                i += 1;
            }
        }
        i += 1;
    }
    let code = line[..end].trim_end();
    (code, eq_pos.filter(|&p| p < code.len()))
}

fn strip_keyword<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(kw)?;
    let next = rest.chars().next()?;
    if next.is_whitespace() {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn is_valid_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IDENT_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..].iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}
