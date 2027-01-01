# OwO Calc Compute Engine (`apps/owo-calc/src/core/compute/`)

Pure, deterministic, zero-I/O, zero-`unsafe`, zero-raw-`f64` value algebra and compute engine (`PROG-099`, `PROG-102`, `PROG-036`) for `owo-calcd`.

## Module Layout

- `budget.rs` — Multiplicative vector OOM ceilings (`MAX_VECTOR_LEN = 10_000`, `MAX_TAB_TOTAL_ELEMENTS = 100_000`, `MAX_WORKBOOK_TOTAL_ELEMENTS = 500_000` via `Vec::try_reserve_exact`) and proportional pre-execution `O(n)` / `O(n log n)` CPU step budgets (`MAX_EVAL_STEPS_PER_TAB = 50_000`).
- `fx.rs` — Strictly offline exact-decimal `FxTable` with USD/configurable pivot triangulation, `.mmd` `rate` directive overlay, and pure-data staleness checks (zero network fetches, zero clocks).
- `units.rs` — `Copy` 7-exponent `DimVec` dimensional analysis (SI/IEC bytes, time/frequency, length/mass, CSS `px`/`rem`/`em`/`pt`, percent/`bps`, currencies, and affine temperature `°C`/`°F`/`K` vs delta `Δ°C`/`Δ°F`/`ΔK`) using exact rational `Dec128` scale ratios.
- `vector.rs` — Homogeneous-unit 1D `Vector` (`[a, b, ...]`, `a..b`, `linspace(a, b, n)`), elementwise scalar/vector operations, and unit conversions gated by `EvalBudget`.
- `stats.rs` — Budget-gated aggregations (`count`, `sum`, `min`, `max`, `mean`, `var`, `var_sample`, `stdev`, `stdev_sample`, `sort`, `median`, `percentile`, `p50`, `p90`, `p95`, `p99`) charging `O(n)` or `O(n log n)` steps before sorting or allocating.
- `funcs.rs` — Pure non-recursive user-defined `fn name(args) = expr` registry (static recursion/cycle rejection, call depth `<= 8`, lexical parameter binding) plus fast streaming compute-tab evaluator.
- `plot.rs` — Bounded `PlotChartDto` (`<= 256` finite `FiniteF64` samples with domain-error & slope-jump/midpoint pole segmentation), `HistChartDto` (`1..=64` bins + summary), and `SparklineDto` (`<= 64` buckets).
- `mod.rs` — Unified `Value`, `ComputeError`, and public compute re-exports.

## Seams

Pure leaf subsystem under `apps/owo-calc/src/core/` consuming `core::limits` and `core::number`. All external `owod` `config_kv` decoding lives outside `src/core/` in `apps/owo-calc/src/fx_config.rs` (Zone B1 offline).

## Conventions

- **Time units:** `1 yr = 365.25 day = 31_557_600 s` (Julian year), `1 mo = yr / 12 = 2_629_800 s` so `12 mo == 1 yr` identically.
- **Statistics:** `var`/`stdev` compute population variance/standard deviation (`ddof = 0`); `var_sample`/`stdev_sample` compute sample variance/standard deviation (`ddof = 1`, `n >= 2`). `percentile` uses R-7 linear interpolation over sorted elements.

## Invariants

- **COMP-INV-01 (Dimensional soundness):** Addition, subtraction, and conversion require identical `DimVec` exponents; incompatible dimensions (`5 m + 3 s`, `5 m + 3 kg`, `10 px + 1 m`) fail closed with `ComputeError::UnitMismatch`. Enforced by `counterexample_1_dimension_and_affine_temperature_boundaries` in `tests/compute_invariants.rs`.
- **COMP-INV-02 (Affine temperature separation):** Absolute offset temperatures (`°C`, `°F`) prohibit point+point addition (`20°C + 20°C`), scalar multiplication, and compound powers (`UnitMismatch`), while allowing `Point + Delta -> Point` (`20°C + 5Δ°C == 25°C`), `Point - Point -> Delta` (`25°C - 20°C == 5Δ°C`), and exact rational `°C <-> °F <-> K` conversions. Enforced by `counterexample_1_dimension_and_affine_temperature_boundaries`.
- **COMP-INV-03 (Zone B1 offline FX purity):** `FxTable` performs exact single-division `Dec128` triangulation through a configurable pivot currency, rejects non-positive rates (`InvalidFxRate`) and unknown currencies (`MissingFxRate`), and has zero network I/O; `fx_config::FxConfig::from_config_kv` rejects `auto_refresh_rates` fail-closed. Enforced by `unit_conversions_and_offline_fx_match_exact_references` and `fx_config_decodes_config_kv_and_rejects_zone_b1_auto_refresh`.
- **COMP-INV-04 (Pre-allocation multiplicative OOM ceilings):** Every vector allocation validates `len <= MAX_VECTOR_LEN (10_000)`, `tab_elements + len <= MAX_TAB_TOTAL_ELEMENTS (100_000)`, and `workbook_elements + len <= MAX_WORKBOOK_TOTAL_ELEMENTS (500_000)` and reserves via `Vec::try_reserve_exact` before mutating counters or pushing elements (`MemoryBudgetExceeded` on breach with zero counter/heap growth). Enforced by `counterexample_2_vector_oom_budgets_and_workbook_cap`.
- **COMP-INV-05 (Proportional pre-execution CPU step budgets):** `O(n)` vector operations charge `n` steps and `O(n log n)` operations (`sort`, `median`, `percentile`, `p50`/`p90`/`p95`/`p99`) charge `n * ceil_log2(n)` steps against `MAX_EVAL_STEPS_PER_TAB (50_000)` BEFORE allocating scratch buffers or executing loops, rejecting `10_000`-element sorts in `< 1 ms`. Enforced by `counterexample_3_proportional_step_budget_blocks_nlogn_bombs`.
- **COMP-INV-06 (Pure non-recursive functions & lexical scope):** `FnRegistry` statically rejects direct/mutual recursion (`RecursionNotAllowed`) and call chains deeper than `MAX_FN_CALL_DEPTH = 8` (`CallDepthExceeded`), binds parameters lexically without mutating outer variables, and enforces runtime call-depth guards. Enforced by `vectors_stats_and_pure_user_functions`.
- **COMP-INV-07 (Finite pole-guarded plotting & bounded charts):** `PlotChartDto` (`<= 256` points), `HistChartDto` (`1..=64` bins, exact total count), and `SparklineDto` (`<= 64` buckets) store exclusively `FiniteF64` coordinates (`PROG-102`, zero `NaN`/`Inf`) and segment discontinuities (`1/x` -> 2 finite segments without pole-bridging, `x^2` -> 1 continuous segment). Enforced by `counterexample_4_plot_pole_guard_hist_and_sparkline`.
- **COMP-INV-08 (Pure isolation & `PROG-102` float confinement):** Zero forbidden I/O/clock/env/net/process/`regex`/`unsafe` imports and zero raw `f64`/`f32` tokens anywhere under `src/core/compute/`. Enforced by `tests/critical_path_isolation.rs` and `tests/number_oracle.rs`.
