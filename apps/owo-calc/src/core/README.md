# OwO Calc Pure Core (`apps/owo-calc/src/core/`)

Pure, deterministic, zero-I/O computation boundary (`PROG-099`, `PROG-036`) for `owo-calcd`.

## Module Boundaries

Submodules are pre-declared so parallel Wave 2–4 tickets stay disjoint:

- `limits` — Single source of truth for all resource and protocol budgets (`PROG-051`).
- `types` — Shared pure domain types, evaluation records, 512-bit line bitset, and typed errors.
- `number` — Exact base-10 decimal (`Dec128`) and future numeric tower (`FiniteF64`, `Int128`/radix).
- `compute` — Pure value algebra seam (units, FX, vectors, stats, plot sampling in Wave 3).
- `mathmd` — Pure `owo: mathmd/1` frontmatter and expression parser/evaluator.
- `dag` — Pure line/cross-tab dependency mask and topological evaluation seam (Wave 4).

## Invariants

- **CALC-INV-01 (Pure determinism):** `src/core/` MUST NOT import `std::fs`, `std::net`, `std::process`, `std::env`, `SystemTime`, `Instant`, `libc`, `rusqlite`, `owo_sqlite`, `owo_ctl`, or `regex`. Identical inputs always yield bit-identical outputs. Enforced by `tests/critical_path_isolation.rs`.
- **CALC-INV-02 (Exact decimal non-float money):** Base-10 arithmetic (`+`, `-`, `*`, `/`) operates strictly on exact `Dec128` mantissas and scales with no IEEE-754 binary float drift (`0.1 + 0.2 == 0.3`).
- **CALC-INV-03 (Unified bounded caps):** Every payload, line, tab, vector, element, evaluation-step, revision, and state-table cap is defined once in `limits.rs` (`MAX_TAB_BYTES = 65_536`, `MAX_TAB_LINES = 512`, `MAX_TABS_PER_WORKBOOK = 32`, `MAX_VECTOR_LEN = 10_000`, `MAX_TAB_TOTAL_ELEMENTS = 100_000`, `MAX_WORKBOOK_TOTAL_ELEMENTS = 500_000`, `MAX_EVAL_STEPS_PER_TAB = 50_000`, `MAX_TAB_REVISIONS = 25`, `MAX_TAB_REVISIONS_BYTES = 4 MiB`, `MAX_STATE_PAYLOAD_BYTES = 4_096`). Violations fail closed with typed errors and zero mutation.
- **CALC-INV-04 (Zero panics):** `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` applies across `apps/owo-calc`. Overflow, division by zero, and syntax/limit violations return typed `Err` values and never panic.
- **CALC-INV-05 (512-line bitset alignment):** `MAX_TAB_LINES == 512 == 8 * 64`, matching `[u64; 8]` bitset masks (`TabLineBitset`).
- **CALC-INV-06 (Bounded evaluation steps and depth):** Expression parsing and evaluation decrement a per-tab step budget capped at `MAX_EVAL_STEPS_PER_TAB` and enforce a recursion depth cap (`MAX_EXPR_DEPTH = 64`).
- **CALC-INV-07 (Deterministic top-to-bottom variable and `prev` flow):** Assignments bind variables in top-to-bottom line order; `prev` references the most recent successfully evaluated value line and errors cleanly if none exists.
- **CALC-INV-08 (Zone B1 offline purity):** Zero network access, zero automatic FX fetches, and zero subprocess invocations anywhere in `apps/owo-calc/src/`.
