//! The J-1 Fast-vs-Accurate metric kernel.
//!
//! Every formula here is a direct transcription of the pre-registered J-1
//! contract in `docs/validation.md`: identical complete comparison windows
//! with timestamp-aligned hour bins, duration-weighted partial bins, gross
//! site energy that never subtracts PV, the universal ratio rule, and the
//! pre-registered ceilings. The kernel is pure over per-run step samples so
//! the edge cases are exercised without a simulation, while the integration
//! harness feeds it real dwelling steps.

use std::collections::BTreeMap;
use std::fmt;

use chrono::Datelike;
use serde::{Deserialize, Serialize};

/// The exact Corpus C Tier 1B home count fixed by the pre-registered plan.
pub const CORPUS_C_HOME_COUNT: usize = 42;

/// The pre-registered J-1 ceilings, fixed before measurement.
pub mod ceilings {
    pub const HOURLY_LOAD_MBE: f64 = 0.10;
    pub const HOURLY_ZONE_TEMP_RMSE_K: f64 = 0.5;
    pub const FREE_FLOAT_PEAK_DELTA_K: f64 = 1.5;
    pub const FREE_FLOAT_MIN_DELTA_K: f64 = 1.5;
    pub const DELIVERED_ENERGY_RATIO: f64 = 0.10;
    pub const DELIVERED_ENERGY_ACTIVE_MEDIAN: f64 = 0.05;
    pub const CORPUS_C_DELIVERED_MEDIAN: f64 = 0.10;
    pub const CORPUS_C_DELIVERED_P95: f64 = 0.25;
    pub const CORPUS_C_SITE_MEDIAN: f64 = 0.05;
    pub const CORPUS_C_POOLED_TEMP_RMSE_C: f64 = 1.0;
}

/// The J-1 site floors: 1% for load-energy and per-home metrics, 10% for
/// per-channel delivered-energy comparisons.
pub const SITE_FLOOR_LOAD_FRACTION: f64 = 0.01;
pub const SITE_FLOOR_DELIVERED_FRACTION: f64 = 0.10;

const JOULES_PER_KWH: f64 = 3_600_000.0;
const WATTS_PER_KW: f64 = 1_000.0;

#[derive(Debug, Clone, PartialEq)]
pub enum MetricError {
    Empty { context: String },
    InvalidInput { context: String },
    NonFinite { context: String, value: f64 },
    Misaligned { context: String },
    InvalidCorpusCount { expected: usize, actual: usize },
}

impl fmt::Display for MetricError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { context } => write!(f, "{context}: empty"),
            Self::InvalidInput { context } => write!(f, "{context}"),
            Self::NonFinite { context, value } => write!(f, "{context}: non-finite value {value}"),
            Self::Misaligned { context } => write!(f, "{context}"),
            Self::InvalidCorpusCount { expected, actual } => {
                write!(f, "corpus has {actual} homes, expected exactly {expected}")
            }
        }
    }
}

impl std::error::Error for MetricError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Channel {
    Heating,
    Cooling,
}

impl Channel {
    pub const ALL: [Self; 2] = [Self::Heating, Self::Cooling];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Heating => "heating",
            Self::Cooling => "cooling",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureKind {
    Conditioned,
    FreeFloat,
}

/// Whether a run's report carries the electric and/or gas meter columns.
/// Presence is explicit: a present-but-zero column is never treated as
/// absent, and only synthetic IdealHVAC fixtures with neither column use the
/// delivered-energy site fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Metering {
    pub electric: bool,
    pub gas: bool,
}

impl Metering {
    pub const ABSENT: Self = Self {
        electric: false,
        gas: false,
    };
    pub const PRESENT: Self = Self {
        electric: true,
        gas: true,
    };
}

/// One simulation step's inputs to the J-1 kernel.
#[derive(Debug, Clone, PartialEq)]
pub struct StepSample {
    /// Local wall-clock timestamp of the step's interval start, as epoch
    /// seconds. Steps at the same timestamp belong to the same hour bin.
    pub timestamp_s: i64,
    /// Exact simulated duration of the step, in seconds.
    pub duration_s: f64,
    /// Zone temperatures in `ProfileRun::zones` order, in degrees Celsius.
    pub zone_temperatures_c: Vec<f64>,
    /// Delivered HVAC thermal heating power, in watts.
    pub hvac_heating_power_w: f64,
    /// Delivered HVAC thermal cooling power, in watts; either sign, the
    /// kernel integrates its magnitude.
    pub hvac_cooling_power_w: f64,
    /// Net whole-home electric meter power, in kW (positive = import).
    pub total_electric_power_kw: f64,
    /// PV end-use power, in kW (negative = generation).
    pub pv_power_kw: f64,
    /// Whole-home gas meter power, in watts.
    pub gas_power_w: f64,
}

/// Non-blocking diagnostics carried from the finished run's own metrics.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReportedDiagnostics {
    pub peak_power_kw: Option<f64>,
    pub comfort_hours: Option<f64>,
    pub unmet_load_hours: Option<f64>,
    pub component_loads_kwh: BTreeMap<String, f64>,
}

/// One profile's run over the comparison window.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileRun {
    pub zones: Vec<String>,
    pub metering: Metering,
    pub samples: Vec<StepSample>,
    pub diagnostics: Option<ReportedDiagnostics>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HourBin {
    pub hour_index: i64,
    pub weight_s: f64,
    pub heating_kwh: f64,
    pub cooling_kwh: f64,
    pub mean_zone_temperatures_c: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub bins: Vec<HourBin>,
    pub total_duration_s: f64,
    pub heating_kwh: f64,
    pub cooling_kwh: f64,
    pub site_energy_kwh: f64,
    pub peak_zone_temp_c: Vec<f64>,
    pub min_zone_temp_c: Vec<f64>,
    pub peak_electric_power_kw: Option<f64>,
    pub monthly_site_energy_kwh: BTreeMap<u32, f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ZoneTempRmse {
    pub zone: String,
    pub rmse_k: f64,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FreeFloatZoneDelta {
    pub zone: String,
    pub peak_delta_abs_k: f64,
    pub min_delta_abs_k: f64,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FreeFloatMetrics {
    pub zones: Vec<FreeFloatZoneDelta>,
    pub max_peak_delta_abs_k: f64,
    pub max_min_delta_abs_k: f64,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadMbeMetric {
    pub channel: Channel,
    pub numerator_kwh: f64,
    pub denominator_kwh: f64,
    pub ratio: f64,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeliveredEnergyMetric {
    pub channel: Channel,
    pub accurate_kwh: f64,
    pub fast_kwh: f64,
    pub denominator_kwh: f64,
    pub ratio: f64,
    pub active: bool,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gl14Diagnostics {
    pub months: usize,
    pub monthly_nmbe_pct: Option<f64>,
    pub monthly_cv_rmse_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureDiagnostics {
    pub monthly_gl14: Option<Gl14Diagnostics>,
    pub peak_electric_power_kw: [Option<f64>; 2],
    pub comfort_hours: [Option<f64>; 2],
    pub unmet_load_hours: [Option<f64>; 2],
    pub component_loads_kwh: [Option<BTreeMap<String, f64>>; 2],
    pub delivered_kwh: [f64; 2],
    pub site_energy_kwh: [f64; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct FixtureMetrics {
    pub id: String,
    pub kind: FixtureKind,
    pub zone_temp_rmse: Vec<ZoneTempRmse>,
    pub free_float: Option<FreeFloatMetrics>,
    pub load_mbe: Option<Vec<LoadMbeMetric>>,
    pub delivered_energy: Option<Vec<DeliveredEnergyMetric>>,
    pub diagnostics: FixtureDiagnostics,
}

/// Maximum absolute observed error per J-1 metric, never a signed maximum.
/// A field is 0.0 when the corpus contains no fixture exercising that metric.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedMaxAbsError {
    pub hourly_load_mbe_abs: f64,
    pub hourly_zone_temp_rmse_k: f64,
    pub free_float_peak_delta_k: f64,
    pub free_float_min_delta_k: f64,
    pub delivered_energy_ratio: f64,
    pub delivered_energy_active_median: f64,
    pub corpus_c_delivered_median: f64,
    pub corpus_c_delivered_p95: f64,
    pub corpus_c_site_median: f64,
    pub corpus_c_pooled_temp_rmse_c: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AbCorpusMetrics {
    pub fixture_count: usize,
    pub conditioned_count: usize,
    pub free_float_count: usize,
    pub active_channel_count: usize,
    pub active_median_delivered_ratio: f64,
    pub failures: Vec<String>,
    pub observed_max_abs_error: ObservedMaxAbsError,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorpusCHomePair {
    pub home_id: i64,
    pub accurate: ProfileRun,
    pub fast: ProfileRun,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorpusCHomeDiagnostics {
    pub home_id: i64,
    pub pooled_rmse_c: f64,
    pub hourly_load_mbe: [f64; 2],
    pub hourly_load_rmse_kwh: [f64; 2],
    pub near_zero_end_use_ratios: Vec<(Channel, f64)>,
    pub site_energy_kwh: [f64; 2],
    pub delivered_energy_kwh: [f64; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorpusCResult {
    pub home_count: usize,
    pub delivered_ratios: Vec<f64>,
    pub delivered_median: f64,
    pub delivered_p95: f64,
    pub site_ratios: Vec<f64>,
    pub site_median: f64,
    pub pooled_temp_rmse_c: f64,
    pub per_home_rmse_c: Vec<f64>,
    pub per_home_rmse_p95_c: f64,
    pub diagnostics: Vec<CorpusCHomeDiagnostics>,
    pub failures: Vec<String>,
    pub observed_max_abs_error: ObservedMaxAbsError,
    pub passed: bool,
}

/// The universal J-1 ratio rule. A zero denominator passes only when the
/// numerator is also exactly zero; a nonzero numerator over a zero
/// denominator returns `+infinity` so the ceiling check fails.
pub fn ratio(numerator: f64, denominator: f64) -> Result<f64, MetricError> {
    require_finite("ratio numerator", numerator)?;
    require_finite("ratio denominator", denominator)?;
    if denominator < 0.0 {
        return Err(MetricError::InvalidInput {
            context: format!("ratio denominator must be nonnegative, got {denominator}"),
        });
    }
    if denominator > 0.0 {
        Ok(numerator / denominator)
    } else if numerator == 0.0 {
        Ok(0.0)
    } else {
        Ok(f64::INFINITY)
    }
}

/// Median; an even-sized set is the mean of its two central sorted values.
pub fn median(values: &[f64]) -> Result<f64, MetricError> {
    let sorted = sorted_values("median", values, false)?;
    Ok(median_of_sorted(&sorted))
}

/// Nearest-rank p95: `sorted[ceil(0.95 * N) - 1]`, zero-based.
pub fn nearest_rank_95(values: &[f64]) -> Result<f64, MetricError> {
    let sorted = sorted_values("nearest-rank p95", values, false)?;
    Ok(nearest_rank_p95_of_sorted(&sorted))
}

fn median_of_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn nearest_rank_p95_of_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    let rank = (0.95 * n as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(n - 1);
    sorted[index]
}

fn sorted_values(
    context: &str,
    values: &[f64],
    allow_positive_infinity: bool,
) -> Result<Vec<f64>, MetricError> {
    if values.is_empty() {
        return Err(MetricError::Empty {
            context: context.to_string(),
        });
    }
    for (index, &value) in values.iter().enumerate() {
        let accepted_infinity =
            allow_positive_infinity && value.is_infinite() && value.is_sign_positive();
        if value.is_nan() || (value.is_infinite() && !accepted_infinity) {
            return Err(MetricError::NonFinite {
                context: format!("{context} sample {index}"),
                value,
            });
        }
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    Ok(sorted)
}

fn ratio_median(values: &[f64]) -> Result<f64, MetricError> {
    let sorted = sorted_values("ratio median", values, true)?;
    Ok(median_of_sorted(&sorted))
}

fn ratio_nearest_rank_95(values: &[f64]) -> Result<f64, MetricError> {
    let sorted = sorted_values("ratio nearest-rank p95", values, true)?;
    Ok(nearest_rank_p95_of_sorted(&sorted))
}

fn require_finite(context: &str, value: f64) -> Result<(), MetricError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(MetricError::NonFinite {
            context: context.to_string(),
            value,
        })
    }
}

fn step_heating_kwh(sample: &StepSample, duration_s: f64) -> f64 {
    sample.hvac_heating_power_w * duration_s / JOULES_PER_KWH
}

fn step_cooling_kwh(sample: &StepSample, duration_s: f64) -> f64 {
    sample.hvac_cooling_power_w.abs() * duration_s / JOULES_PER_KWH
}

fn step_gross_electric_kwh(sample: &StepSample, duration_s: f64) -> f64 {
    let total_w = sample.total_electric_power_kw * WATTS_PER_KW;
    let pv_generation_w = if sample.pv_power_kw < 0.0 {
        -sample.pv_power_kw * WATTS_PER_KW
    } else {
        0.0
    };
    let load_w = total_w + pv_generation_w;
    if load_w > 0.0 {
        load_w * duration_s / JOULES_PER_KWH
    } else {
        0.0
    }
}

fn step_gas_kwh(sample: &StepSample, duration_s: f64) -> f64 {
    sample.gas_power_w * duration_s / JOULES_PER_KWH
}

fn step_site_energy_kwh(sample: &StepSample, duration_s: f64, metering: Metering) -> f64 {
    if metering.electric || metering.gas {
        let electric = if metering.electric {
            step_gross_electric_kwh(sample, duration_s)
        } else {
            0.0
        };
        let gas = if metering.gas {
            step_gas_kwh(sample, duration_s)
        } else {
            0.0
        };
        electric + gas
    } else {
        step_heating_kwh(sample, duration_s) + step_cooling_kwh(sample, duration_s)
    }
}

/// Summarises one profile run: timestamp-aligned hour bins, delivered
/// HVAC energy, duration-weighted hourly mean temperatures, step-sample
/// extremes, gross site energy, and non-blocking diagnostics.
pub fn summarize_run(run: &ProfileRun) -> Result<RunSummary, MetricError> {
    if run.zones.is_empty() {
        return Err(MetricError::Empty {
            context: "profile run zones".to_string(),
        });
    }
    if run.samples.is_empty() {
        return Err(MetricError::Empty {
            context: "profile run samples".to_string(),
        });
    }
    let zone_count = run.zones.len();
    let mut bin_map: BTreeMap<i64, BinAccumulator> = BTreeMap::new();
    let mut peak_zone = vec![f64::NEG_INFINITY; zone_count];
    let mut min_zone = vec![f64::INFINITY; zone_count];
    let mut peak_electric: Option<f64> = None;
    let mut monthly_site_energy_kwh: BTreeMap<u32, f64> = BTreeMap::new();
    let mut total_duration_s = 0.0;
    let mut total_site_energy_kwh = 0.0;

    for (index, sample) in run.samples.iter().enumerate() {
        require_finite(&format!("sample {index} duration_s"), sample.duration_s)?;
        if sample.duration_s <= 0.0 {
            return Err(MetricError::InvalidInput {
                context: format!("sample {index}: duration_s must be positive"),
            });
        }
        if sample.zone_temperatures_c.len() != zone_count {
            return Err(MetricError::InvalidInput {
                context: format!(
                    "sample {index}: {} zone temperatures for {} zones",
                    sample.zone_temperatures_c.len(),
                    zone_count
                ),
            });
        }
        for (zone_index, &temperature) in sample.zone_temperatures_c.iter().enumerate() {
            require_finite(
                &format!("sample {index} zone {zone_index} temperature_c"),
                temperature,
            )?;
            peak_zone[zone_index] = peak_zone[zone_index].max(temperature);
            min_zone[zone_index] = min_zone[zone_index].min(temperature);
        }
        for (name, value) in [
            ("hvac_heating_power_w", sample.hvac_heating_power_w),
            ("hvac_cooling_power_w", sample.hvac_cooling_power_w),
            ("total_electric_power_kw", sample.total_electric_power_kw),
            ("pv_power_kw", sample.pv_power_kw),
            ("gas_power_w", sample.gas_power_w),
        ] {
            require_finite(&format!("sample {index} {name}"), value)?;
        }
        if sample.hvac_heating_power_w < 0.0 {
            return Err(MetricError::InvalidInput {
                context: format!("sample {index}: hvac_heating_power_w must be nonnegative"),
            });
        }
        if run.metering.gas && sample.gas_power_w < 0.0 {
            return Err(MetricError::InvalidInput {
                context: format!("sample {index}: gas_power_w must be nonnegative"),
            });
        }

        chrono::DateTime::from_timestamp(sample.timestamp_s, 0).ok_or_else(|| {
            MetricError::InvalidInput {
                context: format!("sample {index}: timestamp_s out of range"),
            }
        })?;
        total_duration_s += sample.duration_s;
        if run.metering.electric {
            let gross_kw =
                step_gross_electric_kwh(sample, sample.duration_s) * 3_600.0 / sample.duration_s;
            peak_electric =
                Some(peak_electric.map_or(gross_kw, |current: f64| current.max(gross_kw)));
        }

        // A step is constant over its exact duration, but its interval need
        // not start on an hour boundary. Split it so every bin contains only
        // the duration and energy actually simulated in that clock hour.
        let mut remaining_s = sample.duration_s;
        let mut hour_index = sample.timestamp_s.div_euclid(3_600);
        let mut offset_s = sample.timestamp_s.rem_euclid(3_600) as f64;
        loop {
            let fragment_s = remaining_s.min(3_600.0 - offset_s);
            let bin = bin_map.entry(hour_index).or_insert_with(|| BinAccumulator {
                weight_s: 0.0,
                heating_kwh: 0.0,
                cooling_kwh: 0.0,
                temperature_weighted_sums: vec![0.0; zone_count],
            });
            bin.weight_s += fragment_s;
            bin.heating_kwh += step_heating_kwh(sample, fragment_s);
            bin.cooling_kwh += step_cooling_kwh(sample, fragment_s);
            for (zone_index, &temperature) in sample.zone_temperatures_c.iter().enumerate() {
                bin.temperature_weighted_sums[zone_index] += temperature * fragment_s;
            }

            let hour_start_s =
                hour_index
                    .checked_mul(3_600)
                    .ok_or_else(|| MetricError::InvalidInput {
                        context: format!("sample {index}: timestamp_s out of range"),
                    })?;
            let month = chrono::DateTime::from_timestamp(hour_start_s, 0)
                .ok_or_else(|| MetricError::InvalidInput {
                    context: format!("sample {index}: timestamp_s out of range"),
                })?
                .month();
            let fragment_site = step_site_energy_kwh(sample, fragment_s, run.metering);
            total_site_energy_kwh += fragment_site;
            *monthly_site_energy_kwh.entry(month).or_insert(0.0) += fragment_site;

            remaining_s -= fragment_s;
            if remaining_s <= 0.0 {
                break;
            }
            hour_index = hour_index
                .checked_add(1)
                .ok_or_else(|| MetricError::InvalidInput {
                    context: format!("sample {index}: timestamp_s out of range"),
                })?;
            offset_s = 0.0;
        }
    }

    let mut bins = Vec::with_capacity(bin_map.len());
    let mut heating_kwh = 0.0;
    let mut cooling_kwh = 0.0;
    for (hour_index, bin) in bin_map {
        if bin.weight_s <= 0.0 {
            return Err(MetricError::InvalidInput {
                context: format!("hour bin {hour_index}: nonpositive duration weight"),
            });
        }
        let mean_zone_temperatures_c = bin
            .temperature_weighted_sums
            .into_iter()
            .map(|sum| sum / bin.weight_s)
            .collect();
        heating_kwh += bin.heating_kwh;
        cooling_kwh += bin.cooling_kwh;
        bins.push(HourBin {
            hour_index,
            weight_s: bin.weight_s,
            heating_kwh: bin.heating_kwh,
            cooling_kwh: bin.cooling_kwh,
            mean_zone_temperatures_c,
        });
    }
    let site_energy_kwh = if run.metering.electric || run.metering.gas {
        total_site_energy_kwh
    } else {
        heating_kwh + cooling_kwh
    };
    require_finite("site_energy_kwh", site_energy_kwh)?;

    Ok(RunSummary {
        bins,
        total_duration_s,
        heating_kwh,
        cooling_kwh,
        site_energy_kwh,
        peak_zone_temp_c: peak_zone,
        min_zone_temp_c: min_zone,
        peak_electric_power_kw: peak_electric,
        monthly_site_energy_kwh,
    })
}

struct BinAccumulator {
    weight_s: f64,
    heating_kwh: f64,
    cooling_kwh: f64,
    temperature_weighted_sums: Vec<f64>,
}

fn validate_alignment(
    context: &str,
    accurate: &ProfileRun,
    fast: &ProfileRun,
) -> Result<(), MetricError> {
    if accurate.zones != fast.zones {
        return Err(MetricError::Misaligned {
            context: format!(
                "{context}: zone sets differ: accurate {:?} vs fast {:?}",
                accurate.zones, fast.zones
            ),
        });
    }
    if accurate.samples.len() != fast.samples.len() {
        return Err(MetricError::Misaligned {
            context: format!(
                "{context}: step counts differ: accurate {} vs fast {}",
                accurate.samples.len(),
                fast.samples.len()
            ),
        });
    }
    for (index, (a, f)) in accurate.samples.iter().zip(&fast.samples).enumerate() {
        if a.timestamp_s != f.timestamp_s {
            return Err(MetricError::Misaligned {
                context: format!(
                    "{context}: step {index} timestamps differ: accurate {} vs fast {}",
                    a.timestamp_s, f.timestamp_s
                ),
            });
        }
        if a.duration_s != f.duration_s {
            return Err(MetricError::Misaligned {
                context: format!(
                    "{context}: step {index} durations differ: accurate {} vs fast {}",
                    a.duration_s, f.duration_s
                ),
            });
        }
    }
    Ok(())
}

fn zone_temp_rmse(
    accurate: &[HourBin],
    fast: &[HourBin],
    zones: &[String],
) -> Result<Vec<ZoneTempRmse>, MetricError> {
    if accurate.len() != fast.len() {
        return Err(MetricError::Misaligned {
            context: "hour bin counts differ between profiles".to_string(),
        });
    }
    let mut results = Vec::with_capacity(zones.len());
    for (zone_index, zone) in zones.iter().enumerate() {
        let mut weighted_squared_error = 0.0;
        let mut weight_total = 0.0;
        for (a, f) in accurate.iter().zip(fast) {
            if a.hour_index != f.hour_index || a.weight_s != f.weight_s {
                return Err(MetricError::Misaligned {
                    context: format!(
                        "hour bin mismatch in zone {zone}: accurate hour {} weight {} vs fast hour {} weight {}",
                        a.hour_index, a.weight_s, f.hour_index, f.weight_s
                    ),
                });
            }
            let difference =
                f.mean_zone_temperatures_c[zone_index] - a.mean_zone_temperatures_c[zone_index];
            weighted_squared_error += a.weight_s * difference * difference;
            weight_total += a.weight_s;
        }
        if weight_total <= 0.0 {
            return Err(MetricError::InvalidInput {
                context: format!("zone {zone}: total duration weight is nonpositive"),
            });
        }
        let rmse_k = (weighted_squared_error / weight_total).sqrt();
        require_finite(&format!("zone {zone} temperature RMSE"), rmse_k)?;
        results.push(ZoneTempRmse {
            zone: zone.clone(),
            rmse_k,
            passed: rmse_k <= ceilings::HOURLY_ZONE_TEMP_RMSE_K,
        });
    }
    Ok(results)
}

fn monthly_gl14(accurate: &RunSummary, fast: &RunSummary) -> Option<Gl14Diagnostics> {
    let months: Vec<u32> = accurate.monthly_site_energy_kwh.keys().copied().collect();
    if months.len() < 2 {
        return None;
    }
    let mut observations = Vec::with_capacity(months.len());
    let mut simulations = Vec::with_capacity(months.len());
    for month in &months {
        observations.push(*accurate.monthly_site_energy_kwh.get(month).unwrap_or(&0.0));
        simulations.push(*fast.monthly_site_energy_kwh.get(month).unwrap_or(&0.0));
    }
    let n = observations.len() as f64;
    let mean = observations.iter().sum::<f64>() / n;
    if mean == 0.0 {
        return Some(Gl14Diagnostics {
            months: observations.len(),
            monthly_nmbe_pct: None,
            monthly_cv_rmse_pct: None,
        });
    }
    let residual_sum: f64 = observations
        .iter()
        .zip(&simulations)
        .map(|(o, s)| o - s)
        .sum();
    let squared_sum: f64 = observations
        .iter()
        .zip(&simulations)
        .map(|(o, s)| (o - s) * (o - s))
        .sum();
    Some(Gl14Diagnostics {
        months: observations.len(),
        monthly_nmbe_pct: Some(100.0 * residual_sum / ((n - 1.0) * mean.abs())),
        monthly_cv_rmse_pct: Some(100.0 * (squared_sum / (n - 1.0)).sqrt() / mean.abs()),
    })
}

/// Evaluates one Corpus A/B fixture pair against metrics #1-#4.
pub fn evaluate_fixture(
    id: &str,
    kind: FixtureKind,
    accurate: &ProfileRun,
    fast: &ProfileRun,
) -> Result<FixtureMetrics, MetricError> {
    validate_alignment(id, accurate, fast)?;
    let accurate_summary = summarize_run(accurate)?;
    let fast_summary = summarize_run(fast)?;
    let zone_temp_rmse =
        zone_temp_rmse(&accurate_summary.bins, &fast_summary.bins, &accurate.zones)?;

    let free_float = if kind == FixtureKind::FreeFloat {
        for (profile_label, summary) in [("accurate", &accurate_summary), ("fast", &fast_summary)] {
            for bin in &summary.bins {
                for (channel, kwh) in [
                    (Channel::Heating, bin.heating_kwh),
                    (Channel::Cooling, bin.cooling_kwh),
                ] {
                    if kwh != 0.0 {
                        return Err(MetricError::InvalidInput {
                            context: format!(
                                "free-float fixture {id}: {profile_label} reports nonzero {} \
                                 energy {kwh} kWh in hour bin {}; both profiles must be exactly zero",
                                channel.label(),
                                bin.hour_index
                            ),
                        });
                    }
                }
            }
        }
        let mut zone_deltas = Vec::with_capacity(accurate.zones.len());
        let mut max_peak_delta: f64 = 0.0;
        let mut max_min_delta: f64 = 0.0;
        for (zone_index, zone) in accurate.zones.iter().enumerate() {
            let peak_delta = (fast_summary.peak_zone_temp_c[zone_index]
                - accurate_summary.peak_zone_temp_c[zone_index])
                .abs();
            let min_delta = (fast_summary.min_zone_temp_c[zone_index]
                - accurate_summary.min_zone_temp_c[zone_index])
                .abs();
            require_finite(&format!("free-float {zone} peak delta"), peak_delta)?;
            require_finite(&format!("free-float {zone} min delta"), min_delta)?;
            max_peak_delta = max_peak_delta.max(peak_delta);
            max_min_delta = max_min_delta.max(min_delta);
            zone_deltas.push(FreeFloatZoneDelta {
                zone: zone.clone(),
                peak_delta_abs_k: peak_delta,
                min_delta_abs_k: min_delta,
                passed: peak_delta <= ceilings::FREE_FLOAT_PEAK_DELTA_K
                    && min_delta <= ceilings::FREE_FLOAT_MIN_DELTA_K,
            });
        }
        Some(FreeFloatMetrics {
            passed: zone_deltas.iter().all(|zone| zone.passed),
            zones: zone_deltas,
            max_peak_delta_abs_k: max_peak_delta,
            max_min_delta_abs_k: max_min_delta,
        })
    } else {
        None
    };

    let (load_mbe, delivered_energy) = if kind == FixtureKind::Conditioned {
        let site = accurate_summary.site_energy_kwh;
        let mut load_mbe = Vec::with_capacity(Channel::ALL.len());
        let mut delivered = Vec::with_capacity(Channel::ALL.len());
        for channel in Channel::ALL {
            let value = |bin: &HourBin| match channel {
                Channel::Heating => bin.heating_kwh,
                Channel::Cooling => bin.cooling_kwh,
            };
            let numerator: f64 = accurate_summary
                .bins
                .iter()
                .zip(&fast_summary.bins)
                .map(|(a, f)| value(f) - value(a))
                .sum();
            let accurate_positive_sum: f64 = accurate_summary
                .bins
                .iter()
                .map(|bin| value(bin).max(0.0))
                .sum();
            let denominator = accurate_positive_sum.max(SITE_FLOOR_LOAD_FRACTION * site);
            let mbe_ratio = ratio(numerator, denominator)?;
            load_mbe.push(LoadMbeMetric {
                channel,
                numerator_kwh: numerator,
                denominator_kwh: denominator,
                ratio: mbe_ratio,
                passed: mbe_ratio.is_finite() && mbe_ratio.abs() <= ceilings::HOURLY_LOAD_MBE,
            });

            let accurate_kwh: f64 = accurate_summary.bins.iter().map(value).sum();
            let fast_kwh: f64 = fast_summary.bins.iter().map(value).sum();
            let delivered_denominator = accurate_kwh.max(SITE_FLOOR_DELIVERED_FRACTION * site);
            let delivered_ratio = ratio((fast_kwh - accurate_kwh).abs(), delivered_denominator)?;
            delivered.push(DeliveredEnergyMetric {
                channel,
                accurate_kwh,
                fast_kwh,
                denominator_kwh: delivered_denominator,
                ratio: delivered_ratio,
                active: accurate_kwh > 0.0 || fast_kwh > 0.0,
                passed: delivered_ratio.is_finite()
                    && delivered_ratio <= ceilings::DELIVERED_ENERGY_RATIO,
            });
        }
        (Some(load_mbe), Some(delivered))
    } else {
        (None, None)
    };

    let diagnostics = FixtureDiagnostics {
        monthly_gl14: monthly_gl14(&accurate_summary, &fast_summary),
        peak_electric_power_kw: [
            accurate_summary.peak_electric_power_kw,
            fast_summary.peak_electric_power_kw,
        ],
        comfort_hours: [
            accurate
                .diagnostics
                .as_ref()
                .and_then(|diagnostics| diagnostics.comfort_hours),
            fast.diagnostics
                .as_ref()
                .and_then(|diagnostics| diagnostics.comfort_hours),
        ],
        unmet_load_hours: [
            accurate
                .diagnostics
                .as_ref()
                .and_then(|diagnostics| diagnostics.unmet_load_hours),
            fast.diagnostics
                .as_ref()
                .and_then(|diagnostics| diagnostics.unmet_load_hours),
        ],
        component_loads_kwh: [
            accurate
                .diagnostics
                .as_ref()
                .filter(|diagnostics| !diagnostics.component_loads_kwh.is_empty())
                .map(|diagnostics| diagnostics.component_loads_kwh.clone()),
            fast.diagnostics
                .as_ref()
                .filter(|diagnostics| !diagnostics.component_loads_kwh.is_empty())
                .map(|diagnostics| diagnostics.component_loads_kwh.clone()),
        ],
        delivered_kwh: [
            accurate_summary.heating_kwh + accurate_summary.cooling_kwh,
            fast_summary.heating_kwh + fast_summary.cooling_kwh,
        ],
        site_energy_kwh: [
            accurate_summary.site_energy_kwh,
            fast_summary.site_energy_kwh,
        ],
    };

    Ok(FixtureMetrics {
        id: id.to_string(),
        kind,
        zone_temp_rmse,
        free_float,
        load_mbe,
        delivered_energy,
        diagnostics,
    })
}

/// The active-median population of metric #4: channels with
/// `E_ic > 0 || G_ic > 0`. Channels where both profiles are zero are
/// excluded; an Accurate-zero / Fast-nonzero channel stays in.
pub fn active_median_delivered_ratio(
    channels: &[DeliveredEnergyMetric],
) -> Result<f64, MetricError> {
    let active: Vec<f64> = channels
        .iter()
        .filter(|check| check.active)
        .map(|check| check.ratio)
        .collect();
    if active.is_empty() {
        return Err(MetricError::Empty {
            context: "active delivered-energy channel median".to_string(),
        });
    }
    ratio_median(&active)
}

/// Aggregates Corpus A/B fixture evaluations: every per-fixture gate, the
/// active median over metric #4, the failure list, and the maximum absolute
/// observed error per metric.
pub fn evaluate_ab_corpus(fixtures: &[FixtureMetrics]) -> Result<AbCorpusMetrics, MetricError> {
    if fixtures.is_empty() {
        return Err(MetricError::Empty {
            context: "Corpus A/B fixture set".to_string(),
        });
    }
    let mut failures = Vec::new();
    let mut delivered_active: Vec<DeliveredEnergyMetric> = Vec::new();
    let mut observed = ObservedMaxAbsError::default();
    let mut conditioned_count = 0usize;
    let mut free_float_count = 0usize;

    for fixture in fixtures {
        match fixture.kind {
            FixtureKind::Conditioned => conditioned_count += 1,
            FixtureKind::FreeFloat => free_float_count += 1,
        }
        for zone in &fixture.zone_temp_rmse {
            observed.hourly_zone_temp_rmse_k = observed.hourly_zone_temp_rmse_k.max(zone.rmse_k);
            if !zone.passed {
                failures.push(format!(
                    "{}: zone {} hourly temperature RMSE {:.6} K exceeds {:.2} K",
                    fixture.id,
                    zone.zone,
                    zone.rmse_k,
                    ceilings::HOURLY_ZONE_TEMP_RMSE_K
                ));
            }
        }
        if let Some(free_float) = &fixture.free_float {
            observed.free_float_peak_delta_k = observed
                .free_float_peak_delta_k
                .max(free_float.max_peak_delta_abs_k);
            observed.free_float_min_delta_k = observed
                .free_float_min_delta_k
                .max(free_float.max_min_delta_abs_k);
            for zone in &free_float.zones {
                if zone.peak_delta_abs_k > ceilings::FREE_FLOAT_PEAK_DELTA_K {
                    failures.push(format!(
                        "{}: zone {} free-float peak delta {:.6} K exceeds {:.2} K",
                        fixture.id,
                        zone.zone,
                        zone.peak_delta_abs_k,
                        ceilings::FREE_FLOAT_PEAK_DELTA_K
                    ));
                }
                if zone.min_delta_abs_k > ceilings::FREE_FLOAT_MIN_DELTA_K {
                    failures.push(format!(
                        "{}: zone {} free-float min delta {:.6} K exceeds {:.2} K",
                        fixture.id,
                        zone.zone,
                        zone.min_delta_abs_k,
                        ceilings::FREE_FLOAT_MIN_DELTA_K
                    ));
                }
            }
        }
        if let Some(channels) = &fixture.load_mbe {
            for check in channels {
                observed.hourly_load_mbe_abs = observed.hourly_load_mbe_abs.max(check.ratio.abs());
                if !check.passed {
                    failures.push(format!(
                        "{}: {} hourly load MBE {:.6} exceeds |{:.2}|",
                        fixture.id,
                        check.channel.label(),
                        check.ratio,
                        ceilings::HOURLY_LOAD_MBE
                    ));
                }
            }
        }
        if let Some(channels) = &fixture.delivered_energy {
            for check in channels {
                observed.delivered_energy_ratio = observed.delivered_energy_ratio.max(check.ratio);
                if !check.passed {
                    failures.push(format!(
                        "{}: {} delivered energy ratio {:.6} exceeds {:.2}",
                        fixture.id,
                        check.channel.label(),
                        check.ratio,
                        ceilings::DELIVERED_ENERGY_RATIO
                    ));
                }
            }
            delivered_active.extend(channels.iter().cloned());
        }
    }

    let active_channel_count = delivered_active.iter().filter(|check| check.active).count();
    let active_median = active_median_delivered_ratio(&delivered_active)?;
    observed.delivered_energy_active_median = active_median;
    if active_median > ceilings::DELIVERED_ENERGY_ACTIVE_MEDIAN {
        failures.push(format!(
            "Corpus A/B delivered-energy active median {:.6} exceeds {:.2}",
            active_median,
            ceilings::DELIVERED_ENERGY_ACTIVE_MEDIAN
        ));
    }

    Ok(AbCorpusMetrics {
        fixture_count: fixtures.len(),
        conditioned_count,
        free_float_count,
        active_channel_count,
        active_median_delivered_ratio: active_median,
        passed: failures.is_empty(),
        failures,
        observed_max_abs_error: observed,
    })
}

/// Evaluates the Corpus C metrics #5, #6, and #7 over exactly 42 homes.
pub fn evaluate_corpus_c(homes: &[CorpusCHomePair]) -> Result<CorpusCResult, MetricError> {
    if homes.len() != CORPUS_C_HOME_COUNT {
        return Err(MetricError::InvalidCorpusCount {
            expected: CORPUS_C_HOME_COUNT,
            actual: homes.len(),
        });
    }
    let mut delivered_ratios = Vec::with_capacity(homes.len());
    let mut site_ratios = Vec::with_capacity(homes.len());
    let mut per_home_rmse_c = Vec::with_capacity(homes.len());
    let mut diagnostics = Vec::with_capacity(homes.len());
    let mut pooled_weighted_squared_error = 0.0;
    let mut pooled_weight = 0.0;

    for home in homes {
        validate_alignment(
            &format!("Corpus C home {}", home.home_id),
            &home.accurate,
            &home.fast,
        )?;
        let accurate_summary = summarize_run(&home.accurate)?;
        let fast_summary = summarize_run(&home.fast)?;
        let zone_rmse = zone_temp_rmse(
            &accurate_summary.bins,
            &fast_summary.bins,
            &home.accurate.zones,
        )?;
        let home_weight = accurate_summary.total_duration_s * home.accurate.zones.len() as f64;
        let mut home_weighted_squared_error = 0.0;
        for (zone_index, zone) in zone_rmse.iter().enumerate() {
            let mut zone_squared_error = 0.0;
            for (a, f) in accurate_summary.bins.iter().zip(&fast_summary.bins) {
                let difference =
                    f.mean_zone_temperatures_c[zone_index] - a.mean_zone_temperatures_c[zone_index];
                zone_squared_error += a.weight_s * difference * difference;
            }
            home_weighted_squared_error += zone_squared_error;
            require_finite(
                &format!("Corpus C home {} zone {} RMSE", home.home_id, zone.zone),
                zone.rmse_k,
            )?;
        }
        let home_rmse = (home_weighted_squared_error / home_weight).sqrt();
        pooled_weighted_squared_error += home_weighted_squared_error;
        pooled_weight += home_weight;
        per_home_rmse_c.push(home_rmse);

        let site = accurate_summary.site_energy_kwh;
        let site_fast = fast_summary.site_energy_kwh;
        let accurate_delivered = accurate_summary.heating_kwh + accurate_summary.cooling_kwh;
        let fast_delivered = fast_summary.heating_kwh + fast_summary.cooling_kwh;
        delivered_ratios.push(ratio(
            (fast_delivered - accurate_delivered).abs(),
            accurate_delivered.max(SITE_FLOOR_LOAD_FRACTION * site),
        )?);
        site_ratios.push(ratio((site_fast - site).abs(), site)?);

        let mut hourly_load_mbe = [0.0; 2];
        let mut hourly_load_rmse_kwh = [0.0; 2];
        let mut near_zero_end_use_ratios = Vec::new();
        for (channel_index, channel) in Channel::ALL.into_iter().enumerate() {
            let value = |bin: &HourBin| match channel {
                Channel::Heating => bin.heating_kwh,
                Channel::Cooling => bin.cooling_kwh,
            };
            let numerator: f64 = accurate_summary
                .bins
                .iter()
                .zip(&fast_summary.bins)
                .map(|(a, f)| value(f) - value(a))
                .sum();
            let accurate_positive_sum: f64 = accurate_summary
                .bins
                .iter()
                .map(|bin| value(bin).max(0.0))
                .sum();
            hourly_load_mbe[channel_index] = ratio(
                numerator,
                accurate_positive_sum.max(SITE_FLOOR_LOAD_FRACTION * site),
            )?;
            let mut squared = 0.0;
            let mut weight = 0.0;
            for (a, f) in accurate_summary.bins.iter().zip(&fast_summary.bins) {
                let difference = value(f) - value(a);
                squared += a.weight_s * difference * difference;
                weight += a.weight_s;
            }
            hourly_load_rmse_kwh[channel_index] = (squared / weight).sqrt();

            let accurate_kwh: f64 = accurate_summary.bins.iter().map(value).sum();
            if accurate_kwh <= SITE_FLOOR_LOAD_FRACTION * site {
                let fast_kwh: f64 = fast_summary.bins.iter().map(value).sum();
                near_zero_end_use_ratios.push((
                    channel,
                    ratio(
                        (fast_kwh - accurate_kwh).abs(),
                        accurate_kwh.max(SITE_FLOOR_LOAD_FRACTION * site),
                    )?,
                ));
            }
        }

        diagnostics.push(CorpusCHomeDiagnostics {
            home_id: home.home_id,
            pooled_rmse_c: home_rmse,
            hourly_load_mbe,
            hourly_load_rmse_kwh,
            near_zero_end_use_ratios,
            site_energy_kwh: [site, site_fast],
            delivered_energy_kwh: [accurate_delivered, fast_delivered],
        });
    }

    let delivered_median = ratio_median(&delivered_ratios)?;
    let delivered_p95 = ratio_nearest_rank_95(&delivered_ratios)?;
    let site_median = ratio_median(&site_ratios)?;
    let per_home_rmse_p95_c = nearest_rank_95(&per_home_rmse_c)?;
    let pooled_temp_rmse_c = (pooled_weighted_squared_error / pooled_weight).sqrt();
    require_finite("Corpus C pooled temperature RMSE", pooled_temp_rmse_c)?;

    let mut failures = Vec::new();
    if delivered_ratios
        .iter()
        .chain(site_ratios.iter())
        .any(|ratio_value| !ratio_value.is_finite())
    {
        failures.push(
            "Corpus C contains a non-finite per-home ratio (nonzero over zero fails closed)"
                .to_string(),
        );
    }
    if delivered_median > ceilings::CORPUS_C_DELIVERED_MEDIAN {
        failures.push(format!(
            "Corpus C delivered-energy median {delivered_median:.6} exceeds {:.2}",
            ceilings::CORPUS_C_DELIVERED_MEDIAN
        ));
    }
    if delivered_p95 > ceilings::CORPUS_C_DELIVERED_P95 {
        failures.push(format!(
            "Corpus C delivered-energy p95 {delivered_p95:.6} exceeds {:.2}",
            ceilings::CORPUS_C_DELIVERED_P95
        ));
    }
    if site_median > ceilings::CORPUS_C_SITE_MEDIAN {
        failures.push(format!(
            "Corpus C site-energy median {site_median:.6} exceeds {:.2}",
            ceilings::CORPUS_C_SITE_MEDIAN
        ));
    }
    if pooled_temp_rmse_c > ceilings::CORPUS_C_POOLED_TEMP_RMSE_C {
        failures.push(format!(
            "Corpus C pooled temperature RMSE {pooled_temp_rmse_c:.6} C exceeds {:.2} C",
            ceilings::CORPUS_C_POOLED_TEMP_RMSE_C
        ));
    }

    let observed_max_abs_error = ObservedMaxAbsError {
        corpus_c_delivered_median: delivered_median,
        corpus_c_delivered_p95: delivered_p95,
        corpus_c_site_median: site_median,
        corpus_c_pooled_temp_rmse_c: pooled_temp_rmse_c,
        ..ObservedMaxAbsError::default()
    };

    Ok(CorpusCResult {
        home_count: homes.len(),
        delivered_ratios,
        delivered_median,
        delivered_p95,
        site_ratios,
        site_median,
        pooled_temp_rmse_c,
        per_home_rmse_c,
        per_home_rmse_p95_c,
        diagnostics,
        passed: failures.is_empty(),
        failures,
        observed_max_abs_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_zone(zones: &[&str], samples: Vec<StepSample>, metering: Metering) -> ProfileRun {
        ProfileRun {
            zones: zones.iter().map(|zone| (*zone).to_string()).collect(),
            metering,
            samples,
            diagnostics: None,
        }
    }

    fn sample(
        timestamp_s: i64,
        duration_s: f64,
        temperature_c: f64,
        heating_w: f64,
        cooling_w: f64,
    ) -> StepSample {
        StepSample {
            timestamp_s,
            duration_s,
            zone_temperatures_c: vec![temperature_c],
            hvac_heating_power_w: heating_w,
            hvac_cooling_power_w: cooling_w,
            total_electric_power_kw: 0.0,
            pv_power_kw: 0.0,
            gas_power_w: 0.0,
        }
    }

    fn metered_sample(
        timestamp_s: i64,
        duration_s: f64,
        temperature_c: f64,
        total_electric_power_kw: f64,
        pv_power_kw: f64,
        gas_power_w: f64,
    ) -> StepSample {
        StepSample {
            timestamp_s,
            duration_s,
            zone_temperatures_c: vec![temperature_c],
            hvac_heating_power_w: 0.0,
            hvac_cooling_power_w: 0.0,
            total_electric_power_kw,
            pv_power_kw,
            gas_power_w,
        }
    }

    #[test]
    fn ratio_handles_zero_denominator_rules() {
        assert_eq!(ratio(0.0, 0.0).unwrap(), 0.0);
        assert_eq!(ratio(0.0, 2.0).unwrap(), 0.0);
        assert_eq!(ratio(4.0, 2.0).unwrap(), 2.0);
        assert_eq!(ratio(-4.0, 2.0).unwrap(), -2.0);
        let inf = ratio(5.0, 0.0).unwrap();
        assert!(inf.is_infinite() && inf.is_sign_positive());
        assert!(ratio(1.0, -1.0).is_err());
        assert!(ratio(f64::NAN, 1.0).is_err());
        assert!(ratio(1.0, f64::INFINITY).is_err());
    }

    #[test]
    fn median_handles_even_sets() {
        assert_eq!(median(&[3.0, 1.0, 2.0]).unwrap(), 2.0);
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]).unwrap(), 2.5);
        assert_eq!(median(&[7.0]).unwrap(), 7.0);
        assert!(median(&[]).is_err());
        assert!(median(&[1.0, f64::NAN]).is_err());
        assert!(median(&[1.0, f64::INFINITY]).is_err());
    }

    #[test]
    fn nearest_rank_p95_uses_ceiling_rank() {
        let values: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(nearest_rank_95(&values).unwrap(), 19.0);
        let values42: Vec<f64> = (1..=42).map(f64::from).collect();
        assert_eq!(nearest_rank_95(&values42).unwrap(), 40.0);
        let values100: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(nearest_rank_95(&values100).unwrap(), 95.0);
        assert_eq!(nearest_rank_95(&[9.0]).unwrap(), 9.0);
        assert!(nearest_rank_95(&[]).is_err());
        assert!(nearest_rank_95(&[f64::NAN]).is_err());
        assert!(nearest_rank_95(&[f64::INFINITY]).is_err());
    }

    #[test]
    fn partial_bins_are_weighted_by_actual_duration() {
        let accurate = one_zone(
            &["Indoor"],
            vec![
                sample(0, 1_800.0, 20.0, 0.0, 0.0),
                sample(3_600, 3_600.0, 20.0, 0.0, 0.0),
            ],
            Metering::ABSENT,
        );
        let fast = one_zone(
            &["Indoor"],
            vec![
                sample(0, 1_800.0, 21.0, 0.0, 0.0),
                sample(3_600, 3_600.0, 22.0, 0.0, 0.0),
            ],
            Metering::ABSENT,
        );
        let metrics = evaluate_fixture("partial", FixtureKind::Conditioned, &accurate, &fast)
            .expect("partial bins evaluate");
        let expected = ((1_800.0 * 1.0 + 3_600.0 * 4.0) / 5_400.0_f64).sqrt();
        assert!((metrics.zone_temp_rmse[0].rmse_k - expected).abs() < 1e-12);
        let summary = summarize_run(&accurate).expect("summary");
        assert_eq!(summary.bins.len(), 2);
        assert_eq!(summary.bins[0].weight_s, 1_800.0);
        assert_eq!(summary.bins[1].weight_s, 3_600.0);
        assert_eq!(summary.total_duration_s, 5_400.0);
    }

    #[test]
    fn steps_crossing_hour_boundaries_split_energy_and_temperature_weights() {
        let run = one_zone(
            &["Indoor"],
            vec![
                sample(1_800, 3_600.0, 20.0, 1_000.0, 0.0),
                sample(5_400, 3_600.0, 22.0, 0.0, 0.0),
            ],
            Metering::ABSENT,
        );

        let summary = summarize_run(&run).expect("hour-crossing steps summarize");
        assert_eq!(summary.bins.len(), 3);
        assert_eq!(summary.bins[0].hour_index, 0);
        assert_eq!(summary.bins[0].weight_s, 1_800.0);
        assert_eq!(summary.bins[0].heating_kwh, 0.5);
        assert_eq!(summary.bins[0].mean_zone_temperatures_c, vec![20.0]);
        assert_eq!(summary.bins[1].hour_index, 1);
        assert_eq!(summary.bins[1].weight_s, 3_600.0);
        assert_eq!(summary.bins[1].heating_kwh, 0.5);
        assert_eq!(summary.bins[1].mean_zone_temperatures_c, vec![21.0]);
        assert_eq!(summary.bins[2].hour_index, 2);
        assert_eq!(summary.bins[2].weight_s, 1_800.0);
        assert_eq!(summary.bins[2].mean_zone_temperatures_c, vec![22.0]);
    }

    #[test]
    fn free_float_metrics_are_not_applicable_and_nonzero_fast_is_rejected() {
        let accurate = one_zone(
            &["Indoor"],
            vec![
                sample(0, 3_600.0, 20.0, 0.0, 0.0),
                sample(3_600, 3_600.0, 22.0, 0.0, 0.0),
            ],
            Metering::ABSENT,
        );
        let fast = one_zone(
            &["Indoor"],
            vec![
                sample(0, 3_600.0, 20.0, 0.0, 0.0),
                sample(3_600, 3_600.0, 23.0, 0.0, 0.0),
            ],
            Metering::ABSENT,
        );
        let metrics = evaluate_fixture("600ff", FixtureKind::FreeFloat, &accurate, &fast)
            .expect("valid free-float pair evaluates");
        assert!(metrics.load_mbe.is_none());
        assert!(metrics.delivered_energy.is_none());
        let free_float = metrics.free_float.expect("free-float metrics");
        assert!(free_float.passed);
        assert!((free_float.max_peak_delta_abs_k - 1.0).abs() < 1e-12);
        assert!(free_float.max_min_delta_abs_k.abs() < 1e-12);

        let bad_fast = one_zone(
            &["Indoor"],
            vec![
                sample(0, 3_600.0, 20.0, 500.0, 0.0),
                sample(3_600, 3_600.0, 20.0, 0.0, 0.0),
            ],
            Metering::ABSENT,
        );
        let err = evaluate_fixture("600ff", FixtureKind::FreeFloat, &accurate, &bad_fast)
            .expect_err("nonzero Fast heating on free-float must fail");
        assert!(err.to_string().contains("free-float"), "{err}");
        assert!(err.to_string().contains("nonzero"), "{err}");
    }

    #[test]
    fn accurate_zero_hours_with_fast_energy_enter_mbe_numerator() {
        let mut accurate = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::PRESENT,
        );
        accurate.samples[0].total_electric_power_kw = 10.0;
        let mut fast = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 1_000.0, 0.0)],
            Metering::PRESENT,
        );
        fast.samples[0].total_electric_power_kw = 11.0;
        let metrics = evaluate_fixture("600", FixtureKind::Conditioned, &accurate, &fast)
            .expect("fixture evaluates");
        let heating = metrics
            .load_mbe
            .as_ref()
            .expect("conditioned metrics")
            .iter()
            .find(|check| check.channel == Channel::Heating)
            .expect("heating channel");
        assert!((heating.numerator_kwh - 1.0).abs() < 1e-12);
        let expected_denominator = (0.01_f64 * 10.0).max(0.0);
        assert!((heating.denominator_kwh - expected_denominator).abs() < 1e-12);
        assert!((heating.ratio - 10.0).abs() < 1e-12);
        assert!(!heating.passed);
    }

    #[test]
    fn cooling_uses_magnitude() {
        let accurate = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 24.0, 0.0, 1_000.0)],
            Metering::ABSENT,
        );
        let fast = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 24.0, 0.0, -1_000.0)],
            Metering::ABSENT,
        );
        let metrics = evaluate_fixture("cool", FixtureKind::Conditioned, &accurate, &fast)
            .expect("signed cooling magnitude evaluates");
        let cooling = metrics
            .delivered_energy
            .as_ref()
            .expect("conditioned metrics")
            .iter()
            .find(|check| check.channel == Channel::Cooling)
            .expect("cooling channel");
        assert!((cooling.accurate_kwh - 1.0).abs() < 1e-12);
        assert!((cooling.fast_kwh - 1.0).abs() < 1e-12);
        assert_eq!(cooling.ratio, 0.0);
        let summary = summarize_run(&fast).expect("summary");
        assert!((summary.cooling_kwh - 1.0).abs() < 1e-12);
    }

    #[test]
    fn metric_denominator_floors_use_site_energy() {
        let mut accurate = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::PRESENT,
        );
        accurate.samples[0].total_electric_power_kw = 100.0;
        let mut fast = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 500.0, 0.0)],
            Metering::PRESENT,
        );
        fast.samples[0].total_electric_power_kw = 100.0;
        let metrics = evaluate_fixture("floors", FixtureKind::Conditioned, &accurate, &fast)
            .expect("fixture evaluates");
        let heating_mbe = &metrics.load_mbe.as_ref().unwrap()[0];
        assert!((heating_mbe.denominator_kwh - 1.0).abs() < 1e-12);
        assert!((heating_mbe.ratio - 0.5).abs() < 1e-12);
        let heating_delivered = &metrics.delivered_energy.as_ref().unwrap()[0];
        assert!((heating_delivered.denominator_kwh - 10.0).abs() < 1e-12);
        assert!((heating_delivered.ratio - 0.05).abs() < 1e-12);
    }

    #[test]
    fn present_zero_meter_columns_never_trigger_ideal_hvac_fallback() {
        let absent = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 2_000.0, 1_000.0)],
            Metering::ABSENT,
        );
        let absent_summary = summarize_run(&absent).expect("fallback summary");
        assert!((absent_summary.site_energy_kwh - 3.0).abs() < 1e-12);

        let present_zero = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 2_000.0, 1_000.0)],
            Metering::PRESENT,
        );
        let present_summary = summarize_run(&present_zero).expect("metered summary");
        assert_eq!(present_summary.site_energy_kwh, 0.0);
    }

    #[test]
    fn metered_site_energy_adds_gas_and_never_subtracts_pv() {
        let mut run = one_zone(
            &["Indoor"],
            vec![metered_sample(0, 3_600.0, 20.0, 2.0, -1.0, 1_000.0)],
            Metering::PRESENT,
        );
        let summary = summarize_run(&run).expect("metered summary");
        // Gross electric = net 2 kW + PV generation 1 kW = 3 kWh; gas = 1 kWh.
        assert!((summary.site_energy_kwh - 4.0).abs() < 1e-12);
        // A gas-less metered run keeps PV out of the subtraction: electric only.
        run.metering = Metering {
            electric: true,
            gas: false,
        };
        let summary = summarize_run(&run).expect("electric-only summary");
        assert!((summary.site_energy_kwh - 3.0).abs() < 1e-12);
    }

    #[test]
    fn active_median_includes_accurate_zero_fast_nonzero_and_excludes_both_zero() {
        let zero_zero = DeliveredEnergyMetric {
            channel: Channel::Heating,
            accurate_kwh: 0.0,
            fast_kwh: 0.0,
            denominator_kwh: 1.0,
            ratio: 0.0,
            active: false,
            passed: true,
        };
        let active_small = DeliveredEnergyMetric {
            channel: Channel::Heating,
            accurate_kwh: 10.0,
            fast_kwh: 10.1,
            denominator_kwh: 10.0,
            ratio: 0.01,
            active: true,
            passed: true,
        };
        let active_fast_only = DeliveredEnergyMetric {
            channel: Channel::Cooling,
            accurate_kwh: 0.0,
            fast_kwh: 5.0,
            denominator_kwh: 10.0,
            ratio: 0.5,
            active: true,
            passed: false,
        };
        let median_with_zero =
            active_median_delivered_ratio(&[zero_zero.clone(), active_small.clone(), zero_zero])
                .expect("active median excludes both-zero channels");
        assert!((median_with_zero - 0.01).abs() < 1e-12);

        let median_with_fast_only =
            active_median_delivered_ratio(&[active_small, active_fast_only])
                .expect("accurate-zero fast-nonzero stays in active median");
        assert!((median_with_fast_only - 0.255).abs() < 1e-12);
        assert!(active_median_delivered_ratio(&[]).is_err());
    }

    #[test]
    fn empty_corpora_and_samples_fail_closed() {
        let empty_run = ProfileRun {
            zones: vec!["Indoor".to_string()],
            metering: Metering::ABSENT,
            samples: Vec::new(),
            diagnostics: None,
        };
        assert!(summarize_run(&empty_run).is_err());
        let no_zones = ProfileRun {
            zones: Vec::new(),
            metering: Metering::ABSENT,
            samples: vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            diagnostics: None,
        };
        assert!(summarize_run(&no_zones).is_err());
        assert!(evaluate_ab_corpus(&[]).is_err());
        let err = evaluate_corpus_c(&[]).expect_err("empty Corpus C must fail");
        assert!(matches!(
            err,
            MetricError::InvalidCorpusCount {
                expected: 42,
                actual: 0
            }
        ));
    }

    #[test]
    fn negative_heating_power_fails_closed() {
        let run = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, -1_000.0, 0.0)],
            Metering::ABSENT,
        );

        let err =
            summarize_run(&run).expect_err("negative heating power must not become zero energy");
        assert!(matches!(err, MetricError::InvalidInput { .. }));
    }

    #[test]
    fn non_finite_inputs_fail_closed() {
        let mut run = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::PRESENT,
        );
        run.samples[0].zone_temperatures_c[0] = f64::NAN;
        assert!(summarize_run(&run).is_err());
        let mut run = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::PRESENT,
        );
        run.samples[0].gas_power_w = f64::INFINITY;
        assert!(summarize_run(&run).is_err());
        let mut run = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::PRESENT,
        );
        run.samples[0].duration_s = f64::NAN;
        assert!(summarize_run(&run).is_err());
    }

    #[test]
    fn misaligned_profiles_fail_closed() {
        let accurate = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::ABSENT,
        );
        let fast = one_zone(
            &["Indoor"],
            vec![sample(3_600, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::ABSENT,
        );
        let err = evaluate_fixture("misaligned", FixtureKind::Conditioned, &accurate, &fast)
            .expect_err("misaligned timestamps must fail");
        assert!(matches!(err, MetricError::Misaligned { .. }));

        let other_zone = one_zone(
            &["Attic"],
            vec![sample(0, 3_600.0, 20.0, 0.0, 0.0)],
            Metering::ABSENT,
        );
        assert!(
            evaluate_fixture("zones", FixtureKind::Conditioned, &accurate, &other_zone).is_err()
        );
    }

    fn corpus_c_pair(
        home_id: i64,
        accurate_heating_kwh: f64,
        fast_heating_kwh: f64,
        accurate_site_kwh: f64,
        fast_site_kwh: f64,
        zone_delta_c: f64,
    ) -> CorpusCHomePair {
        // 1-hour steps at 1 kW give heating energy in whole kWh via duration.
        let heating_w = |kwh: f64| kwh * 1_000.0;
        let mut accurate = one_zone(
            &["Indoor"],
            vec![metered_sample(
                0,
                3_600.0,
                20.0,
                accurate_site_kwh,
                0.0,
                0.0,
            )],
            Metering {
                electric: true,
                gas: false,
            },
        );
        accurate.samples[0].hvac_heating_power_w = heating_w(accurate_heating_kwh);
        let mut fast = one_zone(
            &["Indoor"],
            vec![metered_sample(
                0,
                3_600.0,
                20.0 + zone_delta_c,
                fast_site_kwh,
                0.0,
                0.0,
            )],
            Metering {
                electric: true,
                gas: false,
            },
        );
        fast.samples[0].hvac_heating_power_w = heating_w(fast_heating_kwh);
        CorpusCHomePair {
            home_id,
            accurate,
            fast,
        }
    }

    #[test]
    fn corpus_c_metrics_medians_p95_and_pooled_rmse() {
        let mut homes = Vec::new();
        for id in 0..42 {
            let ratio_value = if id == 41 { 0.30 } else { (id as f64) * 0.001 };
            let accurate_energy = 100.0;
            let fast_energy = accurate_energy + ratio_value * accurate_energy;
            let site = 1_000.0;
            homes.push(corpus_c_pair(
                id,
                accurate_energy,
                fast_energy,
                site,
                site,
                0.0,
            ));
        }
        // The 42nd home also carries a 2.0 C temperature offset for the maybe-pooled check.
        homes[41].fast.samples[0].zone_temperatures_c[0] = 22.0;
        let result = evaluate_corpus_c(&homes).expect("Corpus C evaluates");
        assert_eq!(result.home_count, 42);
        let expected_median = median(&result.delivered_ratios).unwrap();
        assert_eq!(result.delivered_median, expected_median);
        assert_eq!(
            result.delivered_p95,
            nearest_rank_95(&result.delivered_ratios).unwrap()
        );
        assert_eq!(result.site_median, 0.0);
        // Pooled RMSE over 42 homes x 1 zone x 1 equal bin: sqrt(4/42).
        let expected_rmse = (4.0_f64 / 42.0).sqrt();
        assert!((result.pooled_temp_rmse_c - expected_rmse).abs() < 1e-12);
        assert_eq!(result.per_home_rmse_p95_c, 0.0);
        assert!(result.passed, "failures: {:?}", result.failures);
    }

    #[test]
    fn corpus_c_uses_the_site_floor_when_delivered_energy_is_zero() {
        let mut homes = Vec::new();
        for id in 0..42 {
            let (fast_energy, site) = if id == 0 {
                (1.0, 1_000.0)
            } else {
                (10.0, 1_000.0)
            };
            let accurate_energy = if id == 0 { 0.0 } else { 10.0 };
            homes.push(corpus_c_pair(
                id,
                accurate_energy,
                fast_energy,
                site,
                site,
                0.0,
            ));
        }
        let result = evaluate_corpus_c(&homes).expect("Corpus C evaluates");
        // Metric #5 denominator floor: max(E=0, 0.01*1000) = 10 kWh; 1/10 = 0.1.
        assert!((result.delivered_ratios[0] - 0.1).abs() < 1e-12);
    }

    #[test]
    fn corpus_c_near_zero_end_use_ratios_use_the_one_percent_site_floor() {
        let mut homes = Vec::new();
        for id in 0..42 {
            let accurate_energy = if id == 0 { 0.0 } else { 10.0 };
            let fast_energy = if id == 0 { 5.0 } else { 10.0 };
            homes.push(corpus_c_pair(
                id,
                accurate_energy,
                fast_energy,
                1_000.0,
                1_000.0,
                0.0,
            ));
        }
        let result = evaluate_corpus_c(&homes).expect("Corpus C evaluates");
        let heating_ratio = result.diagnostics[0]
            .near_zero_end_use_ratios
            .iter()
            .find(|(channel, _)| *channel == Channel::Heating)
            .map(|(_, ratio_value)| *ratio_value)
            .expect("zero-heating home has a near-zero heating diagnostic");
        // Near-zero end use uses max(accurate_kwh, 0.01 * site): 5 / 10 = 0.5.
        assert!((heating_ratio - 0.5).abs() < 1e-12);
    }

    #[test]
    fn corpus_c_nonzero_over_zero_site_energy_fails() {
        let mut homes = Vec::new();
        for id in 0..42 {
            let site = if id == 41 { 0.0 } else { 100.0 };
            let fast_site = if id == 41 { 1.0 } else { 100.0 };
            homes.push(corpus_c_pair(id, 10.0, 10.0, site, fast_site, 0.0));
        }
        let result = evaluate_corpus_c(&homes).expect("Corpus C evaluates");
        assert!(result.site_ratios.iter().any(|value| value.is_infinite()));
        assert!(!result.passed);
    }

    #[test]
    fn monthly_gl14_uses_the_common_n_minus_one_denominator() {
        let month_starts: Vec<i64> = (1..=12)
            .map(|month| {
                chrono::NaiveDate::from_ymd_opt(2023, month, 1)
                    .expect("valid month")
                    .and_hms_opt(0, 0, 0)
                    .expect("valid midnight")
                    .and_utc()
                    .timestamp()
            })
            .collect();
        let observations: [f64; 12] = [
            10.0, 12.0, 14.0, 16.0, 18.0, 20.0, 22.0, 24.0, 26.0, 28.0, 30.0, 32.0,
        ];
        let simulations: [f64; 12] = [
            11.0, 13.0, 15.0, 17.0, 19.0, 21.0, 23.0, 25.0, 27.0, 29.0, 31.0, 33.0,
        ];
        let make_run = |values: &[f64; 12]| {
            let samples = month_starts
                .iter()
                .zip(values)
                .map(|(timestamp, value)| {
                    let mut sample = metered_sample(*timestamp, 3_600.0, 20.0, *value, 0.0, 0.0);
                    sample.hvac_heating_power_w = 0.0;
                    sample
                })
                .collect();
            one_zone(
                &["Indoor"],
                samples,
                Metering {
                    electric: true,
                    gas: false,
                },
            )
        };
        let accurate = summarize_run(&make_run(&observations)).expect("accurate summary");
        let fast = summarize_run(&make_run(&simulations)).expect("fast summary");
        let diagnostics =
            monthly_gl14(&accurate, &fast).expect("monthly GL14 diagnostics are present");

        let n = observations.len() as f64;
        let mean: f64 = observations.iter().sum::<f64>() / n;
        let residual_sum: f64 = observations
            .iter()
            .zip(simulations)
            .map(|(observation, simulation)| observation - simulation)
            .sum();
        let squared_sum: f64 = observations
            .iter()
            .zip(simulations)
            .map(|(observation, simulation)| (observation - simulation).powi(2))
            .sum();
        let expected_nmbe = 100.0 * residual_sum / ((n - 1.0) * mean);
        let expected_cv_rmse = 100.0 * (squared_sum / (n - 1.0)).sqrt() / mean;
        assert_eq!(diagnostics.months, 12);
        assert!((diagnostics.monthly_nmbe_pct.expect("NMBE") - expected_nmbe).abs() < 1e-12);
        assert!(
            (diagnostics.monthly_cv_rmse_pct.expect("CV(RMSE)") - expected_cv_rmse).abs() < 1e-12
        );
        let wrong_unit_denominator = 100.0 * (squared_sum / n).sqrt() / mean;
        assert!(
            (diagnostics.monthly_cv_rmse_pct.expect("CV(RMSE)") - wrong_unit_denominator).abs()
                > 1e-3,
            "CV(RMSE) must not use the n denominator"
        );
    }

    #[test]
    fn ab_corpus_reports_max_abs_mbe_never_signed_maximum() {
        let mut accurate = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 10_000.0, 0.0)],
            Metering {
                electric: true,
                gas: false,
            },
        );
        accurate.samples[0].total_electric_power_kw = 100.0;
        let mut fast = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 10_400.0, 0.0)],
            Metering {
                electric: true,
                gas: false,
            },
        );
        fast.samples[0].total_electric_power_kw = 100.0;
        let positive_fixture = evaluate_fixture("600", FixtureKind::Conditioned, &accurate, &fast)
            .expect("positive fixture evaluates");

        let mut negative_fast = one_zone(
            &["Indoor"],
            vec![sample(0, 3_600.0, 20.0, 9_400.0, 0.0)],
            Metering {
                electric: true,
                gas: false,
            },
        );
        negative_fast.samples[0].total_electric_power_kw = 100.0;
        let negative_fixture =
            evaluate_fixture("650", FixtureKind::Conditioned, &accurate, &negative_fast)
                .expect("negative fixture evaluates");
        let positive_mbe = positive_fixture
            .load_mbe
            .as_ref()
            .expect("load MBE")
            .iter()
            .find(|check| check.channel == Channel::Heating)
            .expect("heating MBE")
            .ratio;
        assert!(positive_mbe > 0.0, "positive comparator is {positive_mbe}");
        let negative_mbe = negative_fixture
            .load_mbe
            .as_ref()
            .expect("load MBE")
            .iter()
            .find(|check| check.channel == Channel::Heating)
            .expect("heating MBE")
            .ratio;
        assert!(negative_mbe < 0.0, "negative MBE case is {negative_mbe}");
        assert!(
            negative_mbe.abs() > positive_mbe.abs(),
            "negative magnitude must dominate the positive comparator"
        );

        let ab =
            evaluate_ab_corpus(&[positive_fixture, negative_fixture]).expect("corpus evaluates");
        let heating = &ab.observed_max_abs_error;
        assert_eq!(heating.hourly_load_mbe_abs, negative_mbe.abs());
        assert_eq!(heating.delivered_energy_ratio, negative_mbe.abs());
        assert!(ab.passed, "failures: {:?}", ab.failures);
    }
}
