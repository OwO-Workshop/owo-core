#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! 512-line mixed units/FX/vector/pure-fn tab evaluation latency benchmark (CI Gate 4).
//!
//! Std-only `harness = false` micro-benchmark (zero new `Cargo.lock` dependencies):
//! - `cargo test -p owo-calcd --locked --all-features --bench calc_eval_bench -- --test`
//!   runs fast smoke verification (functional assertions + timing report).
//! - `cargo bench -p owo-calcd --locked --bench calc_eval_bench`
//!   runs full warmup + 1,000 measured iterations and enforces the `< 150 µs` median budget.

use std::hint::black_box;
use std::process::ExitCode;
use std::time::Instant;

use owo_calcd::core::compute::ComputeEnv;
use owo_calcd::core::limits::MAX_TAB_LINES;

/// Target median latency ceiling for a full 512-line mixed tab in release bench mode (`150 µs`).
const MEDIAN_BUDGET_US: f64 = 150.0;

/// Builds a deterministic, representative 512-line mixed sheet exercising offline FX directives,
/// pure user functions, SI/IEC bytes, compound velocities (including non-terminating `100 km/hr
/// in m/s`), CSS typography, affine temperatures with `prev` chaining, non-terminating FX
/// triangulation (`100 EUR in GBP`), `linspace`, elementwise vector arithmetic, stats, and chained
/// scalar variables.
fn build_512_line_mixed_tab() -> String {
    let mut lines: Vec<String> = Vec::with_capacity(MAX_TAB_LINES);
    lines.push("# OwO Calc 512-Line Mixed Benchmark Tab".to_owned());
    lines.push("rate EUR = 0.92".to_owned());
    lines.push("rate GBP = 0.79".to_owned());
    lines.push("rate JPY = 154.5".to_owned());
    lines.push("fn compound(p, r, n) = p * (1 + r)^n".to_owned());
    lines.push("fn bandwidth(gib, sec) = (gib in MB) / sec".to_owned());
    lines.push("fn rem_px(px_val) = px_val in rem".to_owned());
    lines.push("fn warm(c, dc) = (c + dc) in °F".to_owned());
    lines.push("base_vec = [10, 20, 30, 40, 50, 60, 70, 80]".to_owned());
    lines.push("grid = linspace(0, 10, 16)".to_owned());
    lines.push("scaled_vec = base_vec * 2 + 1".to_owned());

    for i in 0..499usize {
        let k = (i % 10) + 1;
        let line = match i % 10 {
            0 => format!("b_{i} = {} GiB in MB", 10 + k),
            1 => {
                if (i / 10).is_multiple_of(5) {
                    format!("v_{i} = 100 km/hr in m/s")
                } else {
                    format!("v_{i} = {} km/hr in m/s", 36 * k)
                }
            }
            2 => format!("u_{i} = {} px in rem", 8 * k),
            3 => format!("t_{i} = {}°C in °F", 15 + k),
            4 => format!("d_{i} = prev + {k}Δ°F"),
            5 => format!("fx_{i} = {} USD in EUR", 100 * k),
            6 => {
                if (i / 10).is_multiple_of(5) {
                    format!("tri_{i} = 100 EUR in GBP")
                } else {
                    format!("tri_{i} = fx_{} in GBP", i - 1)
                }
            }
            7 => format!("fn_{i} = compound({}, 0.05, 4)", 500 * k),
            8 => format!("bw_{i} = bandwidth({k} GiB, 4 s)"),
            _ => match (i / 10) % 5 {
                0 => format!("st_{i} = sum(scaled_vec) + (b_{} / 1 MB)", i - 9),
                1 => format!("st_{i} = mean(grid) * {k}"),
                2 => format!("st_{i} = min(base_vec) + max(base_vec) + {k}"),
                3 => format!("st_{i} = (count(grid) * 1 px) + (rem_px(24 px) in px)"),
                _ => format!("st_{i} = warm(20°C, {k}Δ°C)"),
            },
        };
        lines.push(line);
    }

    lines.push("med_base = median(scaled_vec)".to_owned());
    lines.push(
        "final_kpi = (120 GiB in MB) + (prev * 1 MB) + b_490 + ((fx_495 in USD) / 1 USD) * 1 MB"
            .to_owned(),
    );

    debug_assert_eq!(lines.len(), MAX_TAB_LINES);
    lines.join("\n")
}

fn verify_benchmark_mix(tab: &str) -> Result<(), String> {
    for required in [
        "prev +",
        "linspace(",
        "base_vec * 2 + 1",
        "100 km/hr in m/s",
        "100 EUR in GBP",
        "fx_495 in USD",
        "sum(scaled_vec) + (b_",
    ] {
        if !tab.contains(required) {
            return Err(format!(
                "benchmark tab missing representative construct '{required}'"
            ));
        }
    }
    Ok(())
}

fn percentile_sorted(sorted: &[u64], pct: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    (sorted[idx] as f64) / 1_000.0
}

fn run_bench(test_mode: bool) -> Result<(), String> {
    let tab = build_512_line_mixed_tab();
    verify_benchmark_mix(&tab)?;
    let line_count = tab.lines().count();
    if line_count != MAX_TAB_LINES {
        return Err(format!(
            "benchmark tab must have {MAX_TAB_LINES} lines, got {line_count}"
        ));
    }

    let mut env = ComputeEnv::new();
    let sanity = env.eval_tab(&tab).map_err(|e| format!("eval_tab failed: {e}"))?;
    if sanity.error_count != 0 {
        return Err(format!(
            "512-line benchmark tab produced {} errors",
            sanity.error_count
        ));
    }
    if sanity.evaluated_lines < 490 {
        return Err(format!(
            "expected >= 490 evaluated lines, got {}",
            sanity.evaluated_lines
        ));
    }
    let last_display = sanity
        .last_value
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    if last_display != "141351.178944 MB" {
        return Err(format!(
            "unexpected final_kpi '{last_display}', expected '141351.178944 MB'"
        ));
    }

    let warmup = if test_mode { 16 } else { 200 };
    let iters = if test_mode { 64 } else { 1_000 };

    for _ in 0..warmup {
        let res = env
            .eval_tab(black_box(&tab))
            .map_err(|e| format!("warmup eval_tab failed: {e}"))?;
        black_box(res.evaluated_lines);
    }

    let mut samples_ns: Vec<u64> = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let res = env
            .eval_tab(black_box(&tab))
            .map_err(|e| format!("measured eval_tab failed: {e}"))?;
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        black_box((res.evaluated_lines, res.steps_used));
        samples_ns.push(elapsed_ns);
    }
    samples_ns.sort_unstable();

    let min_us = (samples_ns[0] as f64) / 1_000.0;
    let p50_us = percentile_sorted(&samples_ns, 50);
    let p95_us = percentile_sorted(&samples_ns, 95);
    let p99_us = percentile_sorted(&samples_ns, 99);
    let max_us = (samples_ns[samples_ns.len() - 1] as f64) / 1_000.0;
    let mode = if test_mode { "smoke" } else { "bench" };

    println!(
        "CALC_EVAL_BENCH: mode={mode} lines={line_count} evaluated={} iters={iters} min_us={min_us:.2} p50_us={p50_us:.2} p95_us={p95_us:.2} p99_us={p99_us:.2} max_us={max_us:.2} budget_us={MEDIAN_BUDGET_US:.2} kpi={last_display}",
        sanity.evaluated_lines
    );

    if !test_mode && p50_us >= MEDIAN_BUDGET_US {
        return Err(format!(
            "512-line eval p50 {p50_us:.2} us exceeded Gate 4 budget ({MEDIAN_BUDGET_US:.2} us)"
        ));
    }

    Ok(())
}

fn main() -> ExitCode {
    let test_mode = std::env::args().any(|arg| arg == "--test");
    match run_bench(test_mode) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("calc_eval_bench failed: {err}");
            ExitCode::FAILURE
        }
    }
}
