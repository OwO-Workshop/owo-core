#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Invariant, counterexample, negative-control, DoS, and oracle test suite for
//! `owo_calcd::core::compute` and `owo_calcd::fx_config`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use owo_calcd::core::compute::budget::{
    ceil_log2, nlogn_cost, EvalBudget, MemoryBudget, MemoryBudgetKind,
};
use owo_calcd::core::compute::funcs::{parse_expr, parse_fn_def};
use owo_calcd::core::compute::fx::{CurrencyCode, FxDirective, FxTable};
use owo_calcd::core::compute::plot::{
    build_histogram, build_sparkline, MAX_HIST_BINS, MAX_PLOT_SAMPLES, MAX_SPARKLINE_BUCKETS,
};
use owo_calcd::core::compute::stats::{
    count, max, mean, median, min, p50, p90, p95, p99, percentile, sort, stdev, stdev_sample, sum,
    var, var_sample,
};
use owo_calcd::core::compute::units::{DimVec, Quantity, Unit, UnitContext};
use owo_calcd::core::compute::vector::Vector;
use owo_calcd::core::compute::{ComputeEnv, ComputeError, Value};
use owo_calcd::core::limits::{
    MAX_EVAL_STEPS_PER_TAB, MAX_TAB_TOTAL_ELEMENTS, MAX_VECTOR_LEN, MAX_WORKBOOK_TOTAL_ELEMENTS,
};
use owo_calcd::core::number::{Dec128, FiniteF64, Scalar};
use owo_calcd::fx_config::{FxConfig, FxConfigError};
use serde_json::json;

fn expect_scalar(val: Value) -> Result<Quantity, Box<dyn std::error::Error>> {
    match val {
        Value::Scalar(q) => Ok(q),
        other => Err(format!("expected Scalar, got {other:?}").into()),
    }
}

fn expect_dec_str(val: Value) -> Result<String, Box<dyn std::error::Error>> {
    let q = expect_scalar(val)?;
    Ok(q.value.to_string())
}

fn assert_finite_close(
    got: FiniteF64,
    expected: f64,
    tol: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    let diff = (got.get() - expected).abs();
    assert!(
        diff <= tol,
        "expected {expected} (±{tol}), got {} (diff {diff})",
        got.get()
    );
    Ok(())
}

#[test]
fn unit_conversions_and_offline_fx_match_exact_references()
-> Result<(), Box<dyn std::error::Error>> {
    let mut env = ComputeEnv::new();
    env.fx
        .set_rate(CurrencyCode::EUR, Dec128::parse("0.92")?)?;
    env.fx
        .set_rate(CurrencyCode::GBP, Dec128::parse("0.79")?)?;
    env.fx
        .set_rate(CurrencyCode::JPY, Dec128::parse("154.5")?)?;

    let gib_mb = expect_scalar(env.eval_expr_str("120 GiB in MB")?)?;
    assert_eq!(gib_mb.value.to_dec128()?, Dec128::parse("128849.01888")?);
    assert_eq!(gib_mb.unit.symbol(), "MB");

    let kmh_ms = expect_scalar(env.eval_expr_str("100 km/hr in m/s")?)?;
    assert_eq!(
        kmh_ms.value.to_dec128()?,
        Dec128::parse("27.7777777777777777777777777778")?
    );
    assert_eq!(kmh_ms.unit.symbol(), "m/s");

    let kmh_mms = expect_scalar(env.eval_expr_str("100 km/hr in mm/s")?)?;
    assert_eq!(
        kmh_mms.value.to_dec128()?,
        Dec128::parse("27777.7777777777777777777777777778")?
    );

    assert_eq!(
        expect_scalar(env.eval_expr_str("36 km/hr in m/s")?)?
            .value
            .to_dec128()?,
        Dec128::parse("10")?
    );

    let px_rem = expect_scalar(env.eval_expr_str("24 px in rem")?)?;
    assert_eq!(px_rem.value.to_dec128()?, Dec128::parse("1.5")?);
    assert_eq!(px_rem.unit.symbol(), "rem");
    assert_eq!(
        expect_scalar(env.eval_expr_str("24 px in em")?)?
            .value
            .to_dec128()?,
        Dec128::parse("1.5")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("12 pt in px")?)?
            .value
            .to_dec128()?,
        Dec128::parse("16")?
    );

    let mut custom_env = ComputeEnv::with_unit_context(UnitContext {
        css_root_px: Dec128::parse("20")?,
        css_em_px: Dec128::parse("10")?,
    });
    assert_eq!(
        expect_scalar(custom_env.eval_expr_str("24 px in rem")?)?
            .value
            .to_dec128()?,
        Dec128::parse("1.2")?
    );
    assert_eq!(
        expect_scalar(custom_env.eval_expr_str("25 px in em")?)?
            .value
            .to_dec128()?,
        Dec128::parse("2.5")?
    );

    for (expr, expected) in [
        ("1 KiB in B", "1024"),
        ("1 MiB in KiB", "1024"),
        ("1 TiB in GiB", "1024"),
        ("1 KB in B", "1000"),
        ("1 GB in MB", "1000"),
        ("1 TB in GB", "1000"),
        ("1000 us in ms", "1"),
        ("1000 ms in s", "1"),
        ("2 min in s", "120"),
        ("1 day in hr", "24"),
        ("1 wk in day", "7"),
        ("12 mo in yr", "1"),
        ("1 kHz in Hz", "1000"),
        ("1 MHz in kHz", "1000"),
        ("(1 / 10 ms) in Hz", "100"),
        ("10 Hz in s^-1", "10"),
        ("10 Hz in 1/s", "10"),
        ("10 m/s^2 in m*s^-2", "10"),
        ("100 cm in m", "1"),
        ("1 km in m", "1000"),
        ("12 in in ft", "1"),
        ("1 mi in ft", "5280"),
        ("1000 g in kg", "1"),
        ("16 oz in lb", "1"),
        ("1 lb in kg", "0.45359237"),
        ("1e36 nm^4 in m^4", "1"),
        ("1e30 nm^4 in m^4", "0.000001"),
        ("1e-20 km^14 in m^14", "10000000000000000000000"),
    ] {
        let q = expect_scalar(env.eval_expr_str(expr)?)?;
        assert_eq!(
            q.value.to_dec128()?,
            Dec128::parse(expected)?,
            "conversion mismatch for `{expr}`"
        );
    }

    let float_scale = expect_scalar(env.eval_expr_str("(sqrt(1e36) * 1e18) * 1 nm^4 in m^4")?)?;
    assert_finite_close(float_scale.value.to_finite_f64()?, 1.0, 1e-12)?;

    assert_eq!(
        expect_scalar(env.eval_expr_str("100°C in °F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("212")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("20°C in °F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("68")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("68°F in °C")?)?
            .value
            .to_dec128()?,
        Dec128::parse("20")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("-40°C in °F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("-40")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("0°C in K")?)?
            .value
            .to_dec128()?,
        Dec128::parse("273.15")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("273.15 K in °F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("32")?
    );

    let freq_time = expect_scalar(env.eval_expr_str("2 GHz * 1 ns")?)?;
    assert_eq!(freq_time.value.to_dec128()?, Dec128::parse("2")?);
    assert_eq!(freq_time.unit.dim(), DimVec::DIMENSIONLESS);

    assert_eq!(
        expect_scalar(env.eval_expr_str("50 bps in %")?)?
            .value
            .to_dec128()?,
        Dec128::parse("0.5")?
    );
    assert_eq!(expect_dec_str(env.eval_expr_str("200 * 15%")?)?, "30");
    assert_eq!(expect_dec_str(env.eval_expr_str("15% * 200")?)?, "30");
    let pct_div = expect_scalar(env.eval_expr_str("50% / 25%")?)?;
    assert_eq!(pct_div.value.to_dec128()?, Dec128::parse("2")?);
    assert!(pct_div.unit.is_bare_dimensionless());
    assert_eq!(expect_dec_str(env.eval_expr_str("200 / 25%")?)?, "800");
    let dim_pct_div = expect_scalar(env.eval_expr_str("100 m / 50%")?)?;
    assert_eq!(dim_pct_div.value.to_dec128()?, Dec128::parse("200")?);
    assert_eq!(dim_pct_div.unit.symbol(), "m");

    let usd_eur = expect_scalar(env.eval_expr_str("1000 USD in EUR")?)?;
    assert_eq!(usd_eur.value.to_dec128()?, Dec128::parse("920")?);
    assert_eq!(usd_eur.unit.symbol(), "EUR");
    assert_eq!(
        expect_scalar(env.eval_expr_str("920 EUR in USD")?)?
            .value
            .to_dec128()?,
        Dec128::parse("1000")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("92 EUR in GBP")?)?
            .value
            .to_dec128()?,
        Dec128::parse("79")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("100 EUR in GBP")?)?
            .value
            .to_dec128()?,
        Dec128::parse("85.8695652173913043478260869565")?
    );
    assert_eq!(
        env.fx.rate(CurrencyCode::EUR, CurrencyCode::GBP)?,
        Dec128::parse("0.8586956521739130434782608696")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("(100 USD/hr) / (92 EUR)")?)?
            .value
            .to_dec128()?,
        Dec128::parse("0.0002777777777777777777777778")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("((100 USD/s) / (92 EUR)) in Hz")?)?
            .value
            .to_dec128()?,
        Dec128::parse("1")?
    );

    let mut eur_pivot = FxTable::new(CurrencyCode::EUR);
    eur_pivot.set_rate(CurrencyCode::USD, Dec128::parse("1.08")?)?;
    eur_pivot.set_rate(CurrencyCode::GBP, Dec128::parse("0.864")?)?;
    assert_eq!(
        eur_pivot.convert(Dec128::parse("100")?, CurrencyCode::USD, CurrencyCode::GBP)?,
        Dec128::parse("80")?
    );

    let missing = env.eval_expr_str("100 USD in CHF");
    assert!(matches!(
        missing,
        Err(ComputeError::MissingFxRate {
            from: CurrencyCode::USD,
            to,
        }) if to.as_str() == "CHF"
    ));

    let _ = env.eval_line("rate EUR = 0.85")?;
    assert_eq!(
        expect_scalar(env.eval_expr_str("1000 USD in EUR")?)?
            .value
            .to_dec128()?,
        Dec128::parse("850")?
    );

    let _ = env.eval_line("rate = 0.05")?;
    assert_eq!(expect_dec_str(env.eval_expr_str("1000 * rate")?)?, "50");

    let _ = env.eval_line("x = 2")?;
    let m_div_x = expect_scalar(env.eval_expr_str("100 m/x")?)?;
    assert_eq!(m_div_x.value.to_dec128()?, Dec128::parse("50")?);
    assert_eq!(m_div_x.unit.symbol(), "m");

    assert_eq!(expect_dec_str(env.eval_expr_str("round(sqrt(2), 2)")?)?, "1.41");
    assert!(matches!(
        env.eval_expr_str("round(1.5, 29)"),
        Err(ComputeError::DomainError { .. })
    ));
    Ok(())
}

#[test]
fn counterexample_1_dimension_and_affine_temperature_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    let mut env = ComputeEnv::new();

    assert_eq!(
        expect_scalar(env.eval_expr_str("20°C in °F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("68")?
    );
    let add_delta = expect_scalar(env.eval_expr_str("20°C + 5Δ°C")?)?;
    assert_eq!(add_delta.value.to_dec128()?, Dec128::parse("25")?);
    assert_eq!(add_delta.unit.symbol(), "°C");

    let comm_delta = expect_scalar(env.eval_expr_str("5Δ°C + 20°C")?)?;
    assert_eq!(comm_delta.value.to_dec128()?, Dec128::parse("25")?);
    assert_eq!(comm_delta.unit.symbol(), "°C");

    let sub_delta = expect_scalar(env.eval_expr_str("20°C - 5Δ°C")?)?;
    assert_eq!(sub_delta.value.to_dec128()?, Dec128::parse("15")?);
    assert_eq!(sub_delta.unit.symbol(), "°C");

    let sub_points = expect_scalar(env.eval_expr_str("25°C - 20°C")?)?;
    assert_eq!(sub_points.value.to_dec128()?, Dec128::parse("5")?);
    assert_eq!(sub_points.unit.symbol(), "Δ°C");

    assert_eq!(
        expect_scalar(env.eval_expr_str("20°C + 9Δ°F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("25")?
    );
    assert_eq!(
        expect_scalar(env.eval_expr_str("5Δ°C in Δ°F")?)?
            .value
            .to_dec128()?,
        Dec128::parse("9")?
    );
    assert_eq!(expect_dec_str(env.eval_expr_str("-2^2")?)?, "-4");
    assert_eq!(expect_dec_str(env.eval_expr_str("(-2)^2")?)?, "4");
    assert_eq!(
        expect_scalar(env.eval_expr_str("abs(-5Δ°C)")?)?
            .value
            .to_dec128()?,
        Dec128::parse("5")?
    );

    let _ = env.eval_line("room_t = 20°C")?;
    for bad in [
        "5 m + 3 s",
        "5 m - 3 s",
        "5 m + 3 kg",
        "5 m in kg",
        "10 px in m",
        "10 px + 1 m",
        "20°C + 20°C",
        "20°C + 68°F",
        "20°C * 2",
        "20°C / 2",
        "20°C ^ 2",
        "-(20°C)",
        "-room_t",
        "abs(-20°C)",
        "-[20°C, 30°C]",
        "5Δ°C - 20°C",
        "20°C in Δ°C",
        "5Δ°C in °C",
    ] {
        let err = env.eval_expr_str(bad);
        assert!(
            matches!(err, Err(ComputeError::UnitMismatch { .. })),
            "expected UnitMismatch for `{bad}`, got {err:?}"
        );
    }
    Ok(())
}

#[test]
fn fx_config_decodes_config_kv_and_rejects_zone_b1_auto_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    let mut kv = BTreeMap::new();
    kv.insert("calc.fx.base_currency".to_owned(), json!("USD"));
    kv.insert("calc.fx.rate.EUR".to_owned(), json!("0.92"));
    kv.insert("calc.fx.rate.GBP".to_owned(), json!(0.79));
    kv.insert("calc.fx.as_of_epoch_ms".to_owned(), json!(1_700_000_000_000u64));
    kv.insert("display.biome".to_owned(), json!("minimal"));

    let cfg = FxConfig::from_config_kv(&kv)?;
    assert_eq!(cfg.base_currency.as_deref(), Some("USD"));
    assert_eq!(cfg.manual_rates.get("EUR").map(String::as_str), Some("0.92"));
    assert_eq!(cfg.as_of_epoch_ms, Some(1_700_000_000_000));

    let directives = [FxDirective {
        currency: CurrencyCode::EUR,
        rate: Dec128::parse("0.90")?,
    }];
    let table: FxTable = cfg.to_fx_table(&directives)?;
    assert_eq!(
        table.convert(Dec128::parse("100")?, CurrencyCode::USD, CurrencyCode::EUR)?,
        Dec128::parse("90")?
    );
    assert_eq!(
        table.convert(Dec128::parse("100")?, CurrencyCode::USD, CurrencyCode::GBP)?,
        Dec128::parse("79")?
    );
    assert!(!table.is_stale_at(1_700_000_100_000, 3_600_000));
    assert!(table.is_stale_at(1_700_010_000_000, 3_600_000));

    let mut bad_kv = BTreeMap::new();
    bad_kv.insert("calc.fx.auto_refresh_rates".to_owned(), json!(true));
    assert!(matches!(
        FxConfig::from_config_kv(&bad_kv),
        Err(FxConfigError::OfflineZoneViolation(_))
    ));

    assert!(serde_json::from_str::<FxConfig>(r#"{"auto_refresh_rates":true}"#).is_err());

    let mut zero_kv = BTreeMap::new();
    zero_kv.insert("calc.fx.rate.EUR".to_owned(), json!("0"));
    assert!(matches!(
        FxConfig::from_config_kv(&zero_kv),
        Err(FxConfigError::InvalidRate { .. })
    ));

    let mut dup_kv = BTreeMap::new();
    dup_kv.insert("calc.fx.rate.eur".to_owned(), json!("0.90"));
    dup_kv.insert("calc.fx.rates.EUR".to_owned(), json!("0.92"));
    assert!(matches!(
        FxConfig::from_config_kv(&dup_kv),
        Err(FxConfigError::InvalidRate { .. })
    ));

    let mut ws_kv = BTreeMap::new();
    ws_kv.insert("calc.fx.rate.EUR ".to_owned(), json!("0.92"));
    assert!(matches!(
        FxConfig::from_config_kv(&ws_kv),
        Err(FxConfigError::InvalidCurrency(_))
    ));

    let mut bad_pivot_kv = BTreeMap::new();
    bad_pivot_kv.insert("calc.fx.rate.USD".to_owned(), json!("1.5"));
    assert!(matches!(
        FxConfig::from_config_kv(&bad_pivot_kv),
        Err(FxConfigError::InvalidRate { .. })
    ));
    Ok(())
}

#[test]
fn counterexample_2_vector_oom_budgets_and_workbook_cap()
-> Result<(), Box<dyn std::error::Error>> {
    let mut env = ComputeEnv::new();
    let ok_10k = env.eval_expr_str("linspace(0, 1, 10000)")?;
    match ok_10k {
        Value::Vector(v) => assert_eq!(v.len(), MAX_VECTOR_LEN),
        other => return Err(format!("expected Vector, got {other:?}").into()),
    }

    let mut fresh = ComputeEnv::new();
    let err_10001 = fresh.eval_expr_str("linspace(0, 1, 10001)");
    assert!(matches!(
        err_10001,
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::VectorLength,
            requested: 10_001,
            limit: MAX_VECTOR_LEN,
            ..
        })
    ));
    assert_eq!(fresh.budget.memory.tab_elements(), 0);
    // Expression evaluation charges only 4 call/arg steps; linspace charges 0 linear steps on OOM.
    assert!(fresh.budget.steps.steps_used() < 10);

    let mut direct_budget = EvalBudget::new();
    let direct_err = Vector::linspace(
        Quantity::dec(Dec128::zero()),
        Quantity::dec(Dec128::one()),
        MAX_VECTOR_LEN + 1,
        None,
        &mut direct_budget,
    );
    assert!(matches!(
        direct_err,
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::VectorLength,
            ..
        })
    ));
    assert_eq!(direct_budget.memory.tab_elements(), 0);
    assert_eq!(direct_budget.steps.steps_used(), 0);

    let mut huge_lit = String::with_capacity(20_005);
    huge_lit.push('[');
    for i in 0..=MAX_VECTOR_LEN {
        if i > 0 {
            huge_lit.push(',');
        }
        huge_lit.push('1');
    }
    huge_lit.push(']');
    let mut lit_env = ComputeEnv::new();
    assert!(matches!(
        lit_env.eval_expr_str(&huge_lit),
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::VectorLength,
            requested: 10_001,
            limit: MAX_VECTOR_LEN,
            ..
        })
    ));
    assert_eq!(lit_env.budget.memory.tab_elements(), 0);

    let mut mem = MemoryBudget::new();
    let mut held: Vec<Vec<u8>> = Vec::new();
    for _ in 0..10 {
        let v: Vec<u8> = mem.reserve_vec(MAX_VECTOR_LEN)?;
        assert!(v.capacity() >= MAX_VECTOR_LEN);
        held.push(v);
    }
    assert_eq!(mem.tab_elements(), MAX_TAB_TOTAL_ELEMENTS);
    let over_tab = mem.reserve_vec::<u8>(1);
    assert!(matches!(
        over_tab,
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::TabElements,
            requested: 1,
            used: MAX_TAB_TOTAL_ELEMENTS,
            limit: MAX_TAB_TOTAL_ELEMENTS,
        })
    ));
    assert_eq!(mem.tab_elements(), MAX_TAB_TOTAL_ELEMENTS);

    let mut sort_budget = EvalBudget::with_limits(
        MAX_VECTOR_LEN,
        MAX_TAB_TOTAL_ELEMENTS,
        MAX_WORKBOOK_TOTAL_ELEMENTS,
        500_000,
    );
    let v5k = Vector::linspace(
        Quantity::dec(Dec128::zero()),
        Quantity::dec(Dec128::one()),
        5_000,
        None,
        &mut sort_budget,
    )?;
    for _ in 0..9 {
        let _ = sort_budget.memory.reserve_vec::<Scalar>(MAX_VECTOR_LEN)?;
    }
    assert_eq!(sort_budget.memory.tab_elements(), 95_000);
    let sorted_exact_fit = sort(&v5k, &mut sort_budget)?;
    assert_eq!(sorted_exact_fit.len(), 5_000);
    assert_eq!(sort_budget.memory.tab_elements(), 100_000);

    let mut leak_budget = EvalBudget::with_limits(
        MAX_VECTOR_LEN,
        MAX_TAB_TOTAL_ELEMENTS,
        MAX_WORKBOOK_TOTAL_ELEMENTS,
        500_000,
    );
    let v100 = Vector::linspace(
        Quantity::dec(Dec128::one()),
        Quantity::dec(Dec128::from_i128(100)),
        100,
        None,
        &mut leak_budget,
    )?;
    let before_div0 = leak_budget.memory.tab_elements();
    assert!(v100.div_scalar(Quantity::dec(Dec128::zero()), None, &mut leak_budget).is_err());
    assert_eq!(leak_budget.memory.tab_elements(), before_div0);

    let bad_items = [
        Quantity::new(
            Scalar::Dec(Dec128::from_i128(20)),
            Unit::parse("°C", &UnitContext::default())?,
        ),
        Quantity::new(
            Scalar::Dec(Dec128::from_i128(5)),
            Unit::parse("Δ°C", &UnitContext::default())?,
        ),
    ];
    assert!(matches!(
        Vector::from_quantities(&bad_items, None, &mut leak_budget),
        Err(ComputeError::UnitMismatch { .. })
    ));
    assert_eq!(leak_budget.memory.tab_elements(), before_div0);

    let mut syn_env = ComputeEnv::new();
    assert!(matches!(
        syn_env.eval_expr_str("linspace(0, 1, 10000) + @"),
        Err(ComputeError::Parse { .. })
    ));
    assert_eq!(syn_env.budget.memory.tab_elements(), 0);
    assert_eq!(syn_env.budget.steps.steps_used(), 0);

    let mut wide_steps = EvalBudget::with_limits(
        MAX_VECTOR_LEN,
        MAX_TAB_TOTAL_ELEMENTS,
        MAX_WORKBOOK_TOTAL_ELEMENTS,
        200_000,
    );
    let zero = Quantity::dec(Dec128::zero());
    let one = Quantity::dec(Dec128::one());
    let mut vecs = Vec::new();
    for _ in 0..10 {
        vecs.push(Vector::linspace(
            zero,
            one,
            MAX_VECTOR_LEN,
            None,
            &mut wide_steps,
        )?);
    }
    assert_eq!(wide_steps.memory.tab_elements(), MAX_TAB_TOTAL_ELEMENTS);
    assert!(matches!(
        Vector::linspace(zero, one, MAX_VECTOR_LEN, None, &mut wide_steps),
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::TabElements,
            ..
        })
    ));
    assert_eq!(wide_steps.memory.tab_elements(), MAX_TAB_TOTAL_ELEMENTS);

    let mut wb_mem = MemoryBudget::new();
    for _tab in 0..5 {
        wb_mem.reset_tab();
        for _ in 0..10 {
            let _v: Vec<u8> = wb_mem.reserve_vec(MAX_VECTOR_LEN)?;
        }
    }
    assert_eq!(wb_mem.workbook_elements(), MAX_WORKBOOK_TOTAL_ELEMENTS);
    wb_mem.reset_tab();
    assert!(matches!(
        wb_mem.reserve_vec::<u8>(1),
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::WorkbookElements,
            requested: 1,
            used: MAX_WORKBOOK_TOTAL_ELEMENTS,
            limit: MAX_WORKBOOK_TOTAL_ELEMENTS,
        })
    ));
    assert_eq!(wb_mem.workbook_elements(), MAX_WORKBOOK_TOTAL_ELEMENTS);

    let mut reeval_env = ComputeEnv::new();
    for _ in 0..600 {
        let res = reeval_env.eval_tab("a = 1..1000")?;
        assert_eq!(res.error_count, 0);
        assert_eq!(res.tab_elements, 1_000);
    }
    assert_eq!(reeval_env.budget.memory.workbook_elements(), 1_000);

    let mut fx_iso_env = ComputeEnv::new();
    let first_tab = fx_iso_env.eval_tab("rate EUR = 0.85\n100 USD in EUR")?;
    assert_eq!(first_tab.error_count, 0);
    assert_eq!(
        first_tab.last_value.as_ref().map(ToString::to_string).as_deref(),
        Some("85 EUR")
    );
    let second_tab = fx_iso_env.eval_tab("100 USD in EUR")?;
    assert_eq!(second_tab.error_count, 1);
    assert!(second_tab.last_value.is_none());
    Ok(())
}

#[test]
fn negative_control_oom_100001_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
    let mut mem = MemoryBudget::new();
    for _ in 0..10 {
        let _v: Vec<Scalar> = mem.reserve_vec(MAX_VECTOR_LEN)?;
    }
    let attempt = mem.reserve_vec::<Scalar>(1);

    if std::env::var("OWO_CALC_EXPECT_FAIL_OOM").as_deref() == Ok("1") {
        // Negative-control proof hook (`proof.py --expect-fail`): asserting Ok MUST fail closed.
        attempt.map_err(|e| format!("fail-closed OOM guard triggered as expected: {e}"))?;
        return Ok(());
    }

    assert!(matches!(
        attempt,
        Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::TabElements,
            requested: 1,
            used: MAX_TAB_TOTAL_ELEMENTS,
            limit: MAX_TAB_TOTAL_ELEMENTS,
        })
    ));
    Ok(())
}

#[test]
fn counterexample_3_proportional_step_budget_blocks_nlogn_bombs()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(ceil_log2(0), 0);
    assert_eq!(ceil_log2(1), 0);
    assert_eq!(ceil_log2(2), 1);
    assert_eq!(ceil_log2(10_000), 14);
    assert_eq!(nlogn_cost(10_000), 140_000);

    let mut budget = EvalBudget::new();
    let v5k = Vector::linspace(
        Quantity::dec(Dec128::zero()),
        Quantity::dec(Dec128::one()),
        5_000,
        None,
        &mut budget,
    )?;
    let steps_before_sum = budget.steps.steps_used();
    let total = sum(&v5k, &mut budget)?;
    assert_eq!(budget.steps.steps_used() - steps_before_sum, 5_000);
    assert_eq!(total.value.to_dec128()?, Dec128::parse("2500")?);

    let mut bomb_budget = EvalBudget::new();
    let v10k = Vector::linspace(
        Quantity::dec(Dec128::zero()),
        Quantity::dec(Dec128::one()),
        MAX_VECTOR_LEN,
        None,
        &mut bomb_budget,
    )?;
    assert_eq!(bomb_budget.steps.steps_used(), 10_000);

    let t0 = Instant::now();
    let err_med = median(&v10k, &mut bomb_budget);
    let elapsed = t0.elapsed();
    assert!(matches!(
        err_med,
        Err(ComputeError::StepBudgetExceeded {
            requested: 140_000,
            used: 10_000,
            max_steps: MAX_EVAL_STEPS_PER_TAB,
        })
    ));
    assert_eq!(bomb_budget.steps.steps_used(), 10_000);
    assert!(
        elapsed.as_micros() < 1_000,
        "step-budget rejection must fail in < 1 ms before sorting, took {elapsed:?}"
    );

    assert!(matches!(
        p95(&v10k, &mut bomb_budget),
        Err(ComputeError::StepBudgetExceeded {
            requested: 140_000,
            used: 10_000,
            max_steps: MAX_EVAL_STEPS_PER_TAB,
        })
    ));
    assert!(matches!(
        sort(&v10k, &mut bomb_budget),
        Err(ComputeError::StepBudgetExceeded {
            requested: 140_000,
            used: 10_000,
            max_steps: MAX_EVAL_STEPS_PER_TAB,
        })
    ));

    let mut env = ComputeEnv::new();
    assert!(matches!(
        env.eval_expr_str("median(linspace(0, 1, 10000))"),
        Err(ComputeError::StepBudgetExceeded {
            requested: 140_000,
            max_steps: MAX_EVAL_STEPS_PER_TAB,
            ..
        })
    ));

    let mut rep_budget = EvalBudget::new();
    let v2k = Vector::linspace(
        Quantity::dec(Dec128::zero()),
        Quantity::dec(Dec128::from_i128(10)),
        2_000,
        None,
        &mut rep_budget,
    )?;
    assert_eq!(
        median(&v2k, &mut rep_budget)?.value.to_dec128()?,
        Dec128::parse("5")?
    );
    assert_eq!(
        median(&v2k, &mut rep_budget)?.value.to_dec128()?,
        Dec128::parse("5")?
    );
    assert!(matches!(
        median(&v2k, &mut rep_budget),
        Err(ComputeError::StepBudgetExceeded { .. })
    ));
    Ok(())
}

#[test]
fn vectors_stats_and_pure_user_functions() -> Result<(), Box<dyn std::error::Error>> {
    let mut budget = EvalBudget::new();
    let m_unit = Unit::parse("m", &UnitContext::default())?;
    // Unsorted order ensures `sort` and order statistics genuinely sort rather than passing on input order.
    let vec = Vector::from_scalars(
        &[
            Scalar::Dec(Dec128::from_i128(7)),
            Scalar::Dec(Dec128::from_i128(2)),
            Scalar::Dec(Dec128::from_i128(9)),
            Scalar::Dec(Dec128::from_i128(4)),
            Scalar::Dec(Dec128::from_i128(5)),
            Scalar::Dec(Dec128::from_i128(4)),
            Scalar::Dec(Dec128::from_i128(4)),
            Scalar::Dec(Dec128::from_i128(5)),
        ],
        m_unit,
        &mut budget,
    )?;

    assert_eq!(count(&vec, &mut budget)?.value.to_i128_exact()?, 8);
    assert_eq!(sum(&vec, &mut budget)?.value.to_dec128()?, Dec128::from_i128(40));
    assert_eq!(sum(&vec, &mut budget)?.unit.symbol(), "m");
    assert_eq!(mean(&vec, &mut budget)?.value.to_dec128()?, Dec128::from_i128(5));
    assert_eq!(min(&vec, &mut budget)?.value.to_dec128()?, Dec128::from_i128(2));
    assert_eq!(max(&vec, &mut budget)?.value.to_dec128()?, Dec128::from_i128(9));
    assert_eq!(median(&vec, &mut budget)?.value.to_dec128()?, Dec128::parse("4.5")?);
    assert_eq!(p50(&vec, &mut budget)?.value.to_dec128()?, Dec128::parse("4.5")?);
    assert_eq!(p90(&vec, &mut budget)?.value.to_dec128()?, Dec128::parse("7.6")?);
    assert_eq!(p95(&vec, &mut budget)?.value.to_dec128()?, Dec128::parse("8.3")?);
    assert_eq!(p99(&vec, &mut budget)?.value.to_dec128()?, Dec128::parse("8.86")?);
    assert_eq!(var(&vec, &mut budget)?.value.to_dec128()?, Dec128::from_i128(4));
    assert_eq!(var(&vec, &mut budget)?.unit.dim().length, 2);
    assert_eq!(
        var_sample(&vec, &mut budget)?.value.to_dec128()?,
        Dec128::parse("4.5714285714285714285714285714")?
    );
    assert_eq!(stdev(&vec, &mut budget)?.value.to_finite_f64()?, FiniteF64::new(2.0)?);
    assert_eq!(stdev(&vec, &mut budget)?.unit.symbol(), "m");
    assert_finite_close(
        stdev_sample(&vec, &mut budget)?.value.to_finite_f64()?,
        (32.0_f64 / 7.0_f64).sqrt(),
        1e-12,
    )?;
    assert!(matches!(
        percentile(&vec, Dec128::from_i128(101), &mut budget),
        Err(ComputeError::DomainError { .. })
    ));

    let sorted = sort(&vec, &mut budget)?;
    let sorted_vals: Vec<i128> = sorted
        .elements()
        .iter()
        .map(|s| s.to_i128_exact())
        .collect::<Result<_, _>>()?;
    assert_eq!(sorted_vals, vec![2, 4, 4, 4, 5, 5, 7, 9]);

    let mut env = ComputeEnv::new();
    let var_pct = expect_scalar(env.eval_expr_str("var([50%, 70%])")?)?;
    assert_eq!(var_pct.value.to_dec128()?, Dec128::parse("0.01")?);
    assert!(var_pct.unit.is_bare_dimensionless());
    let sd_pct = expect_scalar(env.eval_expr_str("stdev([50%, 70%])")?)?;
    assert_eq!(sd_pct.value.to_finite_f64()?, FiniteF64::new(10.0)?);
    assert_eq!(sd_pct.unit.symbol(), "%");
    assert_eq!(
        expect_scalar(env.eval_expr_str("var([10%, 20%])")?)?
            .value
            .to_dec128()?,
        Dec128::parse("0.0025")?
    );
    let sd_10_20 = expect_scalar(env.eval_expr_str("stdev([10%, 20%])")?)?;
    assert_eq!(sd_10_20.value.to_finite_f64()?, FiniteF64::new(5.0)?);
    assert_eq!(sd_10_20.unit.symbol(), "%");
    assert_eq!(
        expect_scalar(env.eval_expr_str("var([100 bps, 200 bps])")?)?
            .value
            .to_dec128()?,
        Dec128::parse("0.000025")?
    );
    let sd_bps = expect_scalar(env.eval_expr_str("stdev([100 bps, 200 bps])")?)?;
    assert_eq!(sd_bps.value.to_finite_f64()?, FiniteF64::new(50.0)?);
    assert_eq!(sd_bps.unit.symbol(), "bps");

    let _ = env.eval_line("xs = [1, 2, 3, 4]")?;
    assert_eq!(expect_dec_str(env.eval_expr_str("sum(xs * 2 + 1)")?)?, "24");
    assert_eq!(expect_dec_str(env.eval_expr_str("sum(1..5)")?)?, "15");
    assert_eq!(expect_dec_str(env.eval_expr_str("mean(1..5)")?)?, "3");
    let _ = env.eval_line("10 + 5")?;
    assert_eq!(expect_dec_str(env.eval_expr_str("prev * 2")?)?, "30");

    let _ = env.eval_line("x = 999")?;
    assert!(env.get_var("x").is_some());
    assert!(env.vars_snapshot().contains_key("x"));

    let parsed_fn = parse_fn_def("fn triple(a) = a * 3", &env.unit_ctx)?;
    env.fns.register(parsed_fn)?;
    let parsed_tree = parse_expr("triple(7)", &env.unit_ctx)?;
    assert_eq!(expect_dec_str(env.eval_tree(&parsed_tree)?)?, "21");

    let _ = env.eval_line("fn compound(p, r, n) = p * (1 + r)^n")?;
    let _ = env.eval_line("fn sq(x) = x * x")?;
    assert_eq!(
        expect_scalar(env.eval_expr_str("compound(1000, 0.1, 2)")?)?
            .value
            .to_dec128()?,
        Dec128::from_i128(1210)
    );
    assert_eq!(expect_dec_str(env.eval_expr_str("sq(5)")?)?, "25");
    assert_eq!(expect_dec_str(env.eval_expr_str("x")?)?, "999");

    assert!(matches!(
        env.eval_line("fn bad(n) = bad(n - 1)"),
        Err(ComputeError::RecursionNotAllowed { .. })
    ));
    assert!(matches!(
        env.eval_line("fn self_plot(x) = plot(self_plot, -1..1)"),
        Err(ComputeError::RecursionNotAllowed { .. })
    ));

    let _ = env.eval_line("fn f1(x) = x + 1")?;
    let _ = env.eval_line("fn f2(x) = f1(x) + 1")?;
    assert!(matches!(
        env.eval_line("fn f1(x) = f2(x) + 1"),
        Err(ComputeError::RecursionNotAllowed { .. })
    ));

    let _ = env.eval_line("fn abcdefghijklmnopqrstuvwx(t) = t + 1")?;
    let _ = env.eval_line("fn abcdefghijklmnopqrstuvwx_2(t) = abcdefghijklmnopqrstuvwx(t) + 1")?;
    assert_eq!(
        expect_dec_str(env.eval_expr_str("abcdefghijklmnopqrstuvwx_2(5)")?)?,
        "7"
    );
    assert!(matches!(
        env.eval_line(
            "fn very_long_recursive_function_name_over_24_bytes(n) = very_long_recursive_function_name_over_24_bytes(n - 1)"
        ),
        Err(ComputeError::RecursionNotAllowed { .. })
    ));

    let mut depth_env = ComputeEnv::new();
    for i in 1..=8 {
        let def = if i == 1 {
            "fn d1(x) = x + 1".to_owned()
        } else {
            format!("fn d{i}(x) = d{}(x) + 1", i - 1)
        };
        let _ = depth_env.eval_line(&def)?;
    }
    assert_eq!(expect_dec_str(depth_env.eval_expr_str("d8(0)")?)?, "8");
    assert!(matches!(
        depth_env.eval_line("fn d9(x) = d8(x) + 1"),
        Err(ComputeError::CallDepthExceeded { max_depth: 8 })
    ));

    let mut fwd_env = ComputeEnv::new();
    let _ = fwd_env.eval_line("fn fd9(x) = fd8(x) + 1")?;
    for i in 1..=7 {
        let def = if i == 1 {
            "fn fd1(x) = x + 1".to_owned()
        } else {
            format!("fn fd{i}(x) = fd{}(x) + 1", i - 1)
        };
        let _ = fwd_env.eval_line(&def)?;
    }
    assert!(matches!(
        fwd_env.eval_line("fn fd8(x) = fd7(x) + 1"),
        Err(ComputeError::CallDepthExceeded { max_depth: 8 })
    ));

    // Exponential fan-out DAG (16 calls/layer × 7 edges = 16^7 unmemoized paths) must register in O(V+E).
    let mut dag_env = ComputeEnv::new();
    let dag_start = Instant::now();
    let _ = dag_env.eval_line("fn g1(x) = x + 1")?;
    for layer in 2..=8 {
        let terms = vec![format!("g{}(x)", layer - 1); 16].join(" + ");
        let _ = dag_env.eval_line(&format!("fn g{layer}(x) = {terms}"))?;
    }
    assert!(
        dag_start.elapsed().as_millis() < 50,
        "memoized DAG registration should be O(V+E), took {:?}",
        dag_start.elapsed()
    );

    // 20,000-term left-skewed AST inside a fn body must evaluate iteratively without stack overflow.
    let mut deep_env = ComputeEnv::new();
    let mut deep_def = String::from("fn deep_sum(x) = x");
    for _ in 0..20_000 {
        deep_def.push_str("+1");
    }
    let _ = deep_env.eval_line(&deep_def)?;
    assert_eq!(expect_dec_str(deep_env.eval_expr_str("deep_sum(5)")?)?, "20005");

    let mut deep_plot = String::from("plot(1");
    for _ in 0..10_000 {
        deep_plot.push_str(" in m");
    }
    deep_plot.push_str(", 0..1)");
    assert!(matches!(
        deep_env.eval_expr_str(&deep_plot),
        Err(ComputeError::StepBudgetExceeded { .. } | ComputeError::UnitMismatch { .. })
    ));
    Ok(())
}

#[test]
fn counterexample_4_plot_pole_guard_hist_and_sparkline()
-> Result<(), Box<dyn std::error::Error>> {
    let mut env = ComputeEnv::new();

    let inv_plot = match env.eval_expr_str("plot(1/x, -5..5)")? {
        Value::Plot(dto) => *dto,
        other => return Err(format!("expected Plot, got {other:?}").into()),
    };
    assert_eq!(inv_plot.segments.len(), 2);
    assert!(inv_plot.total_points <= MAX_PLOT_SAMPLES);
    assert!(inv_plot.discontinuities >= 1);
    assert!(
        inv_plot.segments[0]
            .points
            .iter()
            .all(|p| p.x < FiniteF64::ZERO && p.y < FiniteF64::ZERO)
    );
    assert!(
        inv_plot.segments[1]
            .points
            .iter()
            .all(|p| p.x > FiniteF64::ZERO && p.y > FiniteF64::ZERO)
    );

    let inv_2 = match env.eval_expr_str("plot(1/x, -2..2)")? {
        Value::Plot(dto) => *dto,
        other => return Err(format!("expected Plot, got {other:?}").into()),
    };
    assert_eq!(inv_2.segments.len(), 2);

    let quad = match env.eval_expr_str("plot(x^2, -2..2)")? {
        Value::Plot(dto) => *dto,
        other => return Err(format!("expected Plot, got {other:?}").into()),
    };
    assert_eq!(quad.segments.len(), 1);
    assert!(quad.total_points <= MAX_PLOT_SAMPLES);
    assert_eq!(quad.discontinuities, 0);

    for (expr, expected_segs) in [
        ("plot(1/x^2, -2..2)", 2usize),
        ("plot(1/(x - 0.003), -5..5)", 2),
        ("plot(1/(x - 0.003)^2, -5..5)", 2),
        ("plot(tan(x), -3..3)", 3),
        ("plot(exp(x) + 1/(x - 9.5), -2..10)", 2),
        ("plot(exp(-2*x) + 1/(x - 3.1), -5..5)", 2),
        ("plot(exp(x), -2..5)", 1),
        ("plot(-x^2, -2..2)", 1),
    ] {
        env.budget.steps.reset();
        let dto = match env.eval_expr_str(expr)? {
            Value::Plot(d) => *d,
            other => return Err(format!("expected Plot for `{expr}`, got {other:?}").into()),
        };
        assert_eq!(
            dto.segments.len(),
            expected_segs,
            "unexpected segment count for `{expr}`"
        );
    }

    env.budget.steps.reset();
    let _ = env.eval_line("fn my_sq(t) = t * t")?;
    let fn_plot = match env.eval_expr_str("plot(my_sq, -2..2)")? {
        Value::Plot(dto) => *dto,
        other => return Err(format!("expected Plot, got {other:?}").into()),
    };
    assert_eq!(fn_plot.segments.len(), 1);
    assert!(fn_plot.y_min >= FiniteF64::ZERO);
    assert_finite_close(fn_plot.y_max, 4.0, 1e-9)?;

    let json_text = serde_json::to_string(&inv_plot)?;
    assert!(!json_text.contains("NaN") && !json_text.contains("Infinity"));
    let roundtrip: owo_calcd::core::compute::plot::PlotChartDto = serde_json::from_str(&json_text)?;
    assert_eq!(roundtrip, inv_plot);

    let mut budget = EvalBudget::new();
    let sample_vec = Vector::linspace(
        Quantity::dec(Dec128::zero()),
        Quantity::dec(Dec128::from_i128(100)),
        200,
        None,
        &mut budget,
    )?;
    let hist_dto = build_histogram(&sample_vec, 10, &mut budget)?;
    assert_eq!(hist_dto.bins.len(), 10);
    for (idx, bin) in hist_dto.bins.iter().enumerate() {
        assert_eq!(bin.count, 20, "bin {idx} count");
        assert_finite_close(bin.low, (idx * 10) as f64, 1e-9)?;
        assert_finite_close(bin.high, ((idx + 1) * 10) as f64, 1e-9)?;
    }
    assert_eq!(hist_dto.summary.count, 200);
    assert_finite_close(hist_dto.summary.min, 0.0, 1e-9)?;
    assert_finite_close(hist_dto.summary.max, 100.0, 1e-9)?;
    assert_finite_close(hist_dto.summary.mean, 50.0, 1e-9)?;
    // Exact population stdev of 200 evenly spaced points on [0, 100]: 100 * sqrt((n+1) / (12*(n-1))).
    let expected_sd = 100.0_f64 * (201.0_f64 / (12.0_f64 * 199.0_f64)).sqrt();
    assert_finite_close(hist_dto.summary.stdev, expected_sd, 1e-9)?;

    env.budget.reset_tab();
    let hist_eval = match env.eval_expr_str("hist(linspace(0, 100, 200), 10)")? {
        Value::Hist(h) => *h,
        other => return Err(format!("expected Hist, got {other:?}").into()),
    };
    assert_eq!(hist_eval.bins.len(), 10);
    assert!(hist_eval.bins.iter().all(|b| b.count == 20));

    assert!(matches!(
        build_histogram(&sample_vec, 0, &mut budget),
        Err(ComputeError::DomainError { .. })
    ));
    assert!(matches!(
        build_histogram(&sample_vec, MAX_HIST_BINS + 1, &mut budget),
        Err(ComputeError::DomainError { .. })
    ));

    let small_vec = Vector::from_scalars(
        &[
            Scalar::Dec(Dec128::from_i128(10)),
            Scalar::Dec(Dec128::from_i128(20)),
            Scalar::Dec(Dec128::from_i128(30)),
            Scalar::Dec(Dec128::from_i128(40)),
        ],
        Unit::NONE,
        &mut budget,
    )?;
    let spark = build_sparkline(&small_vec, 2, &mut budget)?;
    assert_eq!(spark.buckets.len(), 2);
    assert_finite_close(spark.buckets[0], 15.0, 1e-9)?;
    assert_finite_close(spark.buckets[1], 35.0, 1e-9)?;
    assert_finite_close(spark.min, 15.0, 1e-9)?;
    assert_finite_close(spark.max, 35.0, 1e-9)?;

    let spark_eval = match env.eval_expr_str("sparkline([10, 20, 30, 40], 2)")? {
        Value::Sparkline(s) => *s,
        other => return Err(format!("expected Sparkline, got {other:?}").into()),
    };
    assert_eq!(spark_eval, spark);

    assert!(matches!(
        build_sparkline(&sample_vec, 0, &mut budget),
        Err(ComputeError::DomainError { .. })
    ));
    assert!(matches!(
        build_sparkline(&sample_vec, MAX_SPARKLINE_BUCKETS + 1, &mut budget),
        Err(ComputeError::DomainError { .. })
    ));
    let empty_vec = Vector::from_scalars(&[], Unit::NONE, &mut budget)?;
    assert!(matches!(
        build_sparkline(&empty_vec, 4, &mut budget),
        Err(ComputeError::EmptyVector { op: "sparkline" })
    ));
    Ok(())
}

#[test]
fn compute_readme_documents_compute_invariants() -> Result<(), Box<dyn std::error::Error>> {
    let readme_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/core/compute/README.md");
    let readme = fs::read_to_string(&readme_path)?;
    assert!(
        readme.contains("## Invariants"),
        "{} must contain '## Invariants'",
        readme_path.display()
    );
    for idx in 1..=8 {
        let id = format!("COMP-INV-0{idx}");
        assert!(
            readme.contains(&id),
            "{} missing invariant {id}",
            readme_path.display()
        );
    }
    Ok(())
}
