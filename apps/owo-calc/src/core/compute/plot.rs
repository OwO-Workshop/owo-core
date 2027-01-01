//! Bounded plot, histogram, and inline sparkline samplers (`COMP-INV-07`, `PROG-102`).
//!
//! All coordinates and summary values use [`FiniteF64`] (zero `NaN`/`±Inf`, zero raw `f64` tokens).
//! Plot sampling detects both domain/div-by-zero errors and pole-bridging secant jumps via bounded
//! midpoint probing so `plot(1/x, -5..5)` emits 2 clean finite segments without vertical artifacts.

use serde::{Deserialize, Serialize};

use crate::core::number::{FiniteF64, NumberError, Scalar};

use super::budget::{EvalBudget, MemoryBudgetKind};
use super::units::{Quantity, Unit};
use super::vector::Vector;
use super::ComputeError;

/// Maximum sample points emitted in a [`PlotChartDto`].
pub const MAX_PLOT_SAMPLES: usize = 256;

/// Maximum bins permitted in a [`HistChartDto`].
pub const MAX_HIST_BINS: usize = 64;

/// Maximum buckets emitted in an inline [`SparklineDto`].
pub const MAX_SPARKLINE_BUCKETS: usize = 64;

/// Maximum midpoint discontinuity probes executed per plot call to keep step usage bounded.
const MAX_POLE_PROBES: usize = 32;

// shortcut: RawValue serde adapter in plot.rs because FiniteF64 in core/number is frozen in this wave, move Serialize/Deserialize onto FiniteF64 in Wave 4
mod finite_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::core::number::FiniteF64;

    pub(super) fn serialize<S: Serializer>(val: &FiniteF64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(val.get())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<FiniteF64, D::Error> {
        let raw: Box<serde_json::value::RawValue> = Deserialize::deserialize(d)?;
        FiniteF64::parse(raw.get()).map_err(serde::de::Error::custom)
    }
}

mod finite_vec_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::core::number::FiniteF64;

    #[derive(Serialize, Deserialize)]
    struct Wrapper(#[serde(with = "super::finite_serde")] FiniteF64);

    pub(super) fn serialize<S: Serializer>(vals: &[FiniteF64], s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(vals.len()))?;
        for &v in vals {
            seq.serialize_element(&Wrapper(v))?;
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<FiniteF64>, D::Error> {
        let wrapped = Vec::<Wrapper>::deserialize(d)?;
        Ok(wrapped.into_iter().map(|w| w.0).collect())
    }
}

/// Guaranteed-finite 2D coordinate (`NaN` and `±Inf` are unrepresentable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlotPoint {
    /// Horizontal sample coordinate.
    #[serde(with = "finite_serde")]
    pub x: FiniteF64,
    /// Vertical evaluated coordinate.
    #[serde(with = "finite_serde")]
    pub y: FiniteF64,
}

/// Continuous finite polyline segment within a [`PlotChartDto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlotSegment {
    /// Ordered finite sample points along this continuous segment.
    pub points: Vec<PlotPoint>,
}

/// Bounded plot data transfer object (`<= 256` finite sample points, pole-segmented).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlotChartDto {
    /// Continuous finite curve segments broken cleanly across poles and domain errors.
    pub segments: Vec<PlotSegment>,
    /// Left horizontal plot bound.
    #[serde(with = "finite_serde")]
    pub x_min: FiniteF64,
    /// Right horizontal plot bound.
    #[serde(with = "finite_serde")]
    pub x_max: FiniteF64,
    /// Minimum finite sampled `y` value.
    #[serde(with = "finite_serde")]
    pub y_min: FiniteF64,
    /// Maximum finite sampled `y` value.
    #[serde(with = "finite_serde")]
    pub y_max: FiniteF64,
    /// Aggregate finite point count across all segments (`<= MAX_PLOT_SAMPLES`).
    pub total_points: usize,
    /// Number of domain breaks or pole discontinuities inserted between segments.
    pub discontinuities: usize,
    /// Display symbol of the vertical axis unit (empty for dimensionless).
    pub y_unit: String,
}

/// Single histogram bin `[low, high)` (last bin inclusive of `high`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistBinDto {
    /// Inclusive lower bin edge.
    #[serde(with = "finite_serde")]
    pub low: FiniteF64,
    /// Upper bin edge.
    #[serde(with = "finite_serde")]
    pub high: FiniteF64,
    /// Number of elements falling in this bin.
    pub count: usize,
}

/// O(n) finite summary statistics bundled alongside histogram bins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistSummaryDto {
    /// Total sample count (`== sum(bin.count)`).
    pub count: usize,
    /// Minimum finite sample value.
    #[serde(with = "finite_serde")]
    pub min: FiniteF64,
    /// Maximum finite sample value.
    #[serde(with = "finite_serde")]
    pub max: FiniteF64,
    /// Arithmetic mean of finite samples.
    #[serde(with = "finite_serde")]
    pub mean: FiniteF64,
    /// Population standard deviation (`ddof = 0`).
    #[serde(with = "finite_serde")]
    pub stdev: FiniteF64,
}

/// Bounded histogram DTO (`1..=64` bins + summary stats).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistChartDto {
    /// Contiguous histogram bins covering `[summary.min, summary.max]`.
    pub bins: Vec<HistBinDto>,
    /// Summary statistics computed over the source vector.
    pub summary: HistSummaryDto,
    /// Display symbol of the vector unit.
    pub unit: String,
}

/// Bounded inline sparkline DTO (`<= 64` finite buckets) for vector-valued lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparklineDto {
    /// Downsampled finite bucket means (`1..=MAX_SPARKLINE_BUCKETS`).
    #[serde(with = "finite_vec_serde")]
    pub buckets: Vec<FiniteF64>,
    /// Minimum finite bucket value.
    #[serde(with = "finite_serde")]
    pub min: FiniteF64,
    /// Maximum finite bucket value.
    #[serde(with = "finite_serde")]
    pub max: FiniteF64,
    /// Display symbol of the source vector unit.
    pub unit: String,
}

fn finite_abs(v: FiniteF64) -> FiniteF64 {
    if v < FiniteF64::ZERO {
        v.checked_neg()
    } else {
        v
    }
}

fn is_domain_or_pole_error(err: &ComputeError) -> bool {
    matches!(
        err,
        ComputeError::Number(
            NumberError::DivisionByZero
                | NumberError::DomainError
                | NumberError::NonFiniteResult
                | NumberError::Overflow
        ) | ComputeError::DomainError { .. }
    )
}

/// Samples a pure callable `eval_at(x, budget) -> Result<Quantity, ComputeError>` across
/// `[x_min, x_max]` into a pole-segmented [`PlotChartDto`] (`<= MAX_PLOT_SAMPLES` finite points).
pub fn sample_plot<F>(
    x_min: FiniteF64,
    x_max: FiniteF64,
    samples: usize,
    budget: &mut EvalBudget,
    mut eval_at: F,
) -> Result<PlotChartDto, ComputeError>
where
    F: FnMut(Scalar, &mut EvalBudget) -> Result<Quantity, ComputeError>,
{
    if x_min >= x_max {
        return Err(ComputeError::DomainError {
            message: "plot x_min must be strictly less than x_max".to_owned(),
        });
    }
    if !(2..=MAX_PLOT_SAMPLES).contains(&samples) {
        return Err(ComputeError::DomainError {
            message: format!("plot sample count must be in 2..={MAX_PLOT_SAMPLES}, got {samples}"),
        });
    }

    budget.steps.charge_linear(samples)?;
    let span = x_max.checked_sub(x_min)?;
    let denom = FiniteF64::from_i128((samples - 1) as i128);

    let mut raw: Vec<Option<PlotPoint>> = Vec::new();
    raw.try_reserve_exact(samples)
        .map_err(|_| ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::AllocatorRejected,
            requested: samples,
            used: budget.memory.tab_elements(),
            limit: MAX_PLOT_SAMPLES,
        })?;
    let mut y_unit: Option<Unit> = None;

    for i in 0..samples {
        let x = if i == 0 {
            x_min
        } else if i == samples - 1 {
            x_max
        } else {
            let t = FiniteF64::from_i128(i as i128).checked_div(denom)?;
            x_min.checked_add(span.checked_mul(t)?)?
        };

        match eval_at(Scalar::Float(x), budget) {
            Ok(q) => {
                if let Some(expected_unit) = y_unit {
                    let conv = q.convert_to(&expected_unit, None)?;
                    let y = conv.value.to_finite_f64()?;
                    raw.push(Some(PlotPoint { x, y }));
                } else {
                    let y = q.value.to_finite_f64()?;
                    y_unit = Some(q.unit);
                    raw.push(Some(PlotPoint { x, y }));
                }
            }
            Err(err) if is_domain_or_pole_error(&err) => {
                raw.push(None);
            }
            Err(err) => return Err(err),
        }
    }

    let mut step_deltas: Vec<FiniteF64> = Vec::new();
    for pair in raw.windows(2) {
        if let [Some(p0), Some(p1)] = pair {
            if let Ok(diff) = p1.y.checked_sub(p0.y) {
                step_deltas.push(finite_abs(diff));
            }
        }
    }
    step_deltas.sort();
    let med_dy = if step_deltas.is_empty() {
        FiniteF64::ZERO
    } else {
        step_deltas[step_deltas.len() / 2]
    };

    let thresh_16 = FiniteF64::from_i128(16);
    let thresh_8 = FiniteF64::from_i128(8);
    let thresh_3 = FiniteF64::from_i128(3);
    let two = FiniteF64::from_i128(2);
    let half = FiniteF64::ONE.checked_div(two)?;

    let mut segments: Vec<PlotSegment> = Vec::new();
    let mut current: Vec<PlotPoint> = Vec::new();
    let mut discontinuities: usize = 0;
    let mut probes_used: usize = 0;
    let mut had_gap_after_point = false;

    for idx in 0..raw.len() {
        let Some(pt) = raw[idx] else {
            if !current.is_empty() {
                segments.push(PlotSegment { points: current });
                current = Vec::new();
                had_gap_after_point = true;
            }
            continue;
        };

        if had_gap_after_point {
            discontinuities += 1;
            had_gap_after_point = false;
        }

        if let Some(&prev) = current.last() {
            let mut should_break = false;
            if let Ok(dy_signed) = pt.y.checked_sub(prev.y) {
                let dy = finite_abs(dy_signed);
                let prev_slope = if current.len() >= 2 {
                    prev.y.checked_sub(current[current.len() - 2].y).ok()
                } else {
                    None
                };
                let next_slope = raw
                    .get(idx + 1)
                    .and_then(|opt| *opt)
                    .and_then(|next_pt| next_pt.y.checked_sub(pt.y).ok());

                let large_vs_median = med_dy
                    .checked_mul(thresh_16)
                    .is_ok_and(|limit| dy > limit && dy > FiniteF64::ZERO);
                let sign_reversing_spike = prev_slope.is_some_and(|ps| {
                    let opposite = (ps > FiniteF64::ZERO && dy_signed < FiniteF64::ZERO)
                        || (ps < FiniteF64::ZERO && dy_signed > FiniteF64::ZERO);
                    let steep = finite_abs(ps)
                        .checked_mul(thresh_8)
                        .is_ok_and(|lim| dy > lim);
                    opposite && steep
                });
                let opposite_steep_slopes = prev_slope.zip(next_slope).is_some_and(|(ps, ns)| {
                    let opposite = (ps > FiniteF64::ZERO && ns < FiniteF64::ZERO)
                        || (ps < FiniteF64::ZERO && ns > FiniteF64::ZERO);
                    let steep_thresh = med_dy.checked_mul(thresh_8).ok();
                    opposite
                        && steep_thresh.is_some_and(|lim| {
                            finite_abs(ps) > lim && finite_abs(ns) > lim && finite_abs(ps) > FiniteF64::ZERO
                        })
                });
                // Gate `large_vs_median` probes on local non-smoothness or a strict local slope
                // extremum so smooth monotone steep curves (`exp(x)`) do not starve `MAX_POLE_PROBES`,
                // while poles masked by a steep trend (`exp(x) + 1/(x - 9.5)`) still trigger a probe.
                let slope_extremum = prev_slope.zip(next_slope).is_some_and(|(ps, ns)| {
                    (dy_signed > ps && dy_signed > ns) || (dy_signed < ps && dy_signed < ns)
                });
                let locally_spiky = slope_extremum
                    || prev_slope
                        .is_none_or(|ps| finite_abs(ps).checked_mul(thresh_3).is_ok_and(|lim| dy > lim))
                    || next_slope
                        .is_none_or(|ns| finite_abs(ns).checked_mul(thresh_3).is_ok_and(|lim| dy > lim))
                    || prev_slope.is_some_and(|ps| {
                        (ps > FiniteF64::ZERO && dy_signed < FiniteF64::ZERO)
                            || (ps < FiniteF64::ZERO && dy_signed > FiniteF64::ZERO)
                    })
                    || next_slope.is_some_and(|ns| {
                        (ns > FiniteF64::ZERO && dy_signed < FiniteF64::ZERO)
                            || (ns < FiniteF64::ZERO && dy_signed > FiniteF64::ZERO)
                    });

                let should_probe = (large_vs_median && locally_spiky)
                    || sign_reversing_spike
                    || opposite_steep_slopes;

                if should_probe && probes_used < MAX_POLE_PROBES {
                    let mut ax = prev.x;
                    let mut ay = prev.y;
                    let mut bx = pt.x;
                    let mut by = pt.y;
                    let mut width_mult = FiniteF64::ONE;
                    let init_slope_lim = dy.checked_mul(thresh_8).ok();

                    for step in 0..6usize {
                        if probes_used >= MAX_POLE_PROBES {
                            break;
                        }
                        probes_used += 1;
                        let x_mid = ax.checked_add(bx)?.checked_div(two)?;
                        if x_mid == ax || x_mid == bx {
                            break;
                        }
                        match eval_at(Scalar::Float(x_mid), budget) {
                            Ok(mid_q) => {
                                let mid_y = match y_unit {
                                    Some(u) => mid_q.convert_to(&u, None)?.value.to_finite_f64()?,
                                    None => mid_q.value.to_finite_f64()?,
                                };
                                let lo = ay.min(by);
                                let hi = ay.max(by);
                                let seg_dy = match by.checked_sub(ay) {
                                    Ok(d) => finite_abs(d),
                                    Err(_) => {
                                        should_break = true;
                                        break;
                                    }
                                };
                                let margin_res = if step == 0 && opposite_steep_slopes {
                                    let max_s = prev_slope
                                        .map_or(FiniteF64::ZERO, finite_abs)
                                        .max(next_slope.map_or(FiniteF64::ZERO, finite_abs));
                                    max_s.checked_mul(two)
                                } else {
                                    seg_dy.checked_mul(half)
                                };
                                if let Ok(margin) = margin_res {
                                    let overshoot_lo =
                                        lo.checked_sub(margin).is_ok_and(|b| mid_y < b);
                                    let overshoot_hi =
                                        hi.checked_add(margin).is_ok_and(|b| mid_y > b);
                                    let both_neighbors_opposite = step == 0
                                        && prev_slope.is_some_and(|ps| {
                                            (ps > FiniteF64::ZERO && dy_signed < FiniteF64::ZERO)
                                                || (ps < FiniteF64::ZERO
                                                    && dy_signed > FiniteF64::ZERO)
                                        })
                                        && next_slope.is_some_and(|ns| {
                                            (ns > FiniteF64::ZERO && dy_signed < FiniteF64::ZERO)
                                                || (ns < FiniteF64::ZERO
                                                    && dy_signed > FiniteF64::ZERO)
                                        });
                                    if overshoot_lo
                                        || overshoot_hi
                                        || (large_vs_median && both_neighbors_opposite)
                                    {
                                        should_break = true;
                                        break;
                                    }
                                } else {
                                    should_break = true;
                                    break;
                                }

                                let Ok(left_dy_s) = mid_y.checked_sub(ay) else {
                                    should_break = true;
                                    break;
                                };
                                let Ok(right_dy_s) = by.checked_sub(mid_y) else {
                                    should_break = true;
                                    break;
                                };
                                let left_dy = finite_abs(left_dy_s);
                                let right_dy = finite_abs(right_dy_s);
                                width_mult = match width_mult.checked_mul(two) {
                                    Ok(m) => m,
                                    Err(_) => break,
                                };
                                let steepest = left_dy.max(right_dy);
                                // A true pole's secant slope explodes as the interval halves,
                                // whereas smooth curves keep `steepest * 2^k ≈ dy`.
                                if init_slope_lim.is_some_and(|lim| {
                                    lim > FiniteF64::ZERO
                                        && steepest
                                            .checked_mul(width_mult)
                                            .is_ok_and(|scaled| scaled > lim)
                                }) {
                                    should_break = true;
                                    break;
                                }
                                if left_dy >= right_dy {
                                    bx = x_mid;
                                    by = mid_y;
                                } else {
                                    ax = x_mid;
                                    ay = mid_y;
                                }
                            }
                            Err(err) if is_domain_or_pole_error(&err) => {
                                should_break = true;
                                break;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                }
            } else {
                // Overflowing `pt.y - prev.y` across extreme magnitudes is itself a pole bridge.
                should_break = true;
            }

            if should_break {
                segments.push(PlotSegment { points: current });
                current = Vec::new();
                discontinuities += 1;
            }
        }

        current.push(pt);
    }

    if !current.is_empty() {
        segments.push(PlotSegment { points: current });
    }

    let first_y = segments
        .first()
        .and_then(|seg| seg.points.first())
        .map(|pt| pt.y)
        .ok_or_else(|| ComputeError::DomainError {
            message: "plot produced zero finite sample points in range".to_owned(),
        })?;

    let mut total_points = 0usize;
    let mut y_min = first_y;
    let mut y_max = first_y;
    for seg in &segments {
        total_points += seg.points.len();
        for pt in &seg.points {
            y_min = y_min.min(pt.y);
            y_max = y_max.max(pt.y);
        }
    }

    Ok(PlotChartDto {
        segments,
        x_min,
        x_max,
        y_min,
        y_max,
        total_points,
        discontinuities,
        y_unit: y_unit.map_or_else(String::new, |u| u.symbol().to_owned()),
    })
}

/// Builds a bounded histogram (`1..=64` bins) plus `O(n)` finite summary stats from `vec`.
pub fn build_histogram(
    vec: &Vector,
    bin_count: usize,
    budget: &mut EvalBudget,
) -> Result<HistChartDto, ComputeError> {
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: "hist" });
    }
    if !(1..=MAX_HIST_BINS).contains(&bin_count) {
        return Err(ComputeError::DomainError {
            message: format!("histogram bin count must be in 1..={MAX_HIST_BINS}, got {bin_count}"),
        });
    }
    budget.steps.charge_linear(vec.len())?;
    budget.steps.charge(bin_count)?;

    let mut min_v = vec.elements()[0].to_finite_f64()?;
    let mut max_v = min_v;
    let mut sum_v = FiniteF64::ZERO;
    for &elem in vec.elements() {
        let f = elem.to_finite_f64()?;
        if f < min_v {
            min_v = f;
        }
        if f > max_v {
            max_v = f;
        }
        sum_v = sum_v.checked_add(f)?;
    }

    let n_f = FiniteF64::from_i128(vec.len() as i128);
    let mean_v = sum_v.checked_div(n_f)?;
    let mut sq_sum = FiniteF64::ZERO;
    for &elem in vec.elements() {
        let diff = elem.to_finite_f64()?.checked_sub(mean_v)?;
        sq_sum = sq_sum.checked_add(diff.checked_mul(diff)?)?;
    }
    let stdev_v = sq_sum.checked_div(n_f)?.sqrt()?;

    let mut counts = vec![0usize; bin_count];
    let range = max_v.checked_sub(min_v)?;
    let bins_f = FiniteF64::from_i128(bin_count as i128);

    if range == FiniteF64::ZERO {
        counts[0] = vec.len();
    } else {
        for &elem in vec.elements() {
            let f = elem.to_finite_f64()?;
            let scaled = f.checked_sub(min_v)?.checked_div(range)?.checked_mul(bins_f)?;
            let idx = (scaled.get() as usize).min(bin_count - 1);
            counts[idx] += 1;
        }
    }

    let mut bins = Vec::new();
    bins.try_reserve_exact(bin_count)
        .map_err(|_| ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::AllocatorRejected,
            requested: bin_count,
            used: budget.memory.tab_elements(),
            limit: MAX_HIST_BINS,
        })?;
    for (idx, count) in counts.into_iter().enumerate() {
        let low = if idx == 0 {
            min_v
        } else {
            let t = FiniteF64::from_i128(idx as i128).checked_div(bins_f)?;
            min_v.checked_add(range.checked_mul(t)?)?
        };
        let high = if idx + 1 == bin_count {
            max_v
        } else {
            let t = FiniteF64::from_i128((idx + 1) as i128).checked_div(bins_f)?;
            min_v.checked_add(range.checked_mul(t)?)?
        };
        bins.push(HistBinDto { low, high, count });
    }

    Ok(HistChartDto {
        bins,
        summary: HistSummaryDto {
            count: vec.len(),
            min: min_v,
            max: max_v,
            mean: mean_v,
            stdev: stdev_v,
        },
        unit: vec.unit().symbol().to_owned(),
    })
}

/// Downsamples a vector into a bounded inline sparkline (`<= 64` finite buckets, `O(n)` steps).
pub fn build_sparkline(
    vec: &Vector,
    max_buckets: usize,
    budget: &mut EvalBudget,
) -> Result<SparklineDto, ComputeError> {
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: "sparkline" });
    }
    if !(1..=MAX_SPARKLINE_BUCKETS).contains(&max_buckets) {
        return Err(ComputeError::DomainError {
            message: format!(
                "sparkline bucket count must be in 1..={MAX_SPARKLINE_BUCKETS}, got {max_buckets}"
            ),
        });
    }
    budget.steps.charge_linear(vec.len())?;

    let len = vec.len();
    let bucket_count = len.min(max_buckets);
    let mut buckets = Vec::new();
    buckets
        .try_reserve_exact(bucket_count)
        .map_err(|_| ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::AllocatorRejected,
            requested: bucket_count,
            used: budget.memory.tab_elements(),
            limit: MAX_SPARKLINE_BUCKETS,
        })?;

    for b in 0..bucket_count {
        let start = b * len / bucket_count;
        let end = ((b + 1) * len / bucket_count).max(start + 1).min(len);
        let mut acc = FiniteF64::ZERO;
        for elem in &vec.elements()[start..end] {
            acc = acc.checked_add(elem.to_finite_f64()?)?;
        }
        let avg = acc.checked_div(FiniteF64::from_i128((end - start) as i128))?;
        buckets.push(avg);
    }

    let mut min_v = buckets[0];
    let mut max_v = buckets[0];
    for &b in buckets.iter().skip(1) {
        if b < min_v {
            min_v = b;
        }
        if b > max_v {
            max_v = b;
        }
    }

    Ok(SparklineDto {
        buckets,
        min: min_v,
        max: max_v,
        unit: vec.unit().symbol().to_owned(),
    })
}
