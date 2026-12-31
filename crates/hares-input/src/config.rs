//! TOML configuration file loading and validation.
//!
//! [`SimulationConfig`] is the single source of truth for temporal settings,
//! output behaviour, and RNG seeding. It deserialises from TOML with
//! field-level defaults so that minimal config files work correctly.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU32;
use std::path::PathBuf;

use chrono::{DateTime, Duration, FixedOffset};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::site_location::SiteLocationOverride;
use crate::weather::{FirstHour, WeatherYear};
use hares_types::ElectricalService;

pub use hares_types::removed_keys::{
    KeyScope, REMOVED_KEYS, RemovedKey, removed_key, removed_key_message,
};

/// Reject the removed keys among a TOML table's top-level keys before the
/// table deserialises. `document` names the surface in the error.
pub fn check_removed_toml_keys(
    table: &toml::Table,
    scope: KeyScope,
    document: &str,
) -> Result<(), ConfigError> {
    for key in table.keys() {
        if let Some(replacement) = removed_key(scope, key) {
            return Err(ConfigError::Validation(format!(
                "configuration key '{key}' was removed from {document}: {replacement}"
            )));
        }
    }
    Ok(())
}

/// Errors produced during config deserialization and validation.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("TOML parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("validation error: {0}")]
    Validation(String),
}

/// What a report selects (`plan.md` 2.2). The `Diagnostics` variant
/// selects the per-step diagnostics variables, declared in the catalogue
/// as one block and appended to the run's schema only when a run requests
/// them; the period frequencies arrive with the reporting-frequency entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    /// The verbosity preset: every variable the selected verbosity tier
    /// emits. The preset is materialized by the variable surface: the
    /// schema (or the catalogue view of a run) is built at the selected
    /// verbosity, so the selection resolves to all of it.
    Verbosity(u8),
    /// Explicit variable names, resolved exactly and case-sensitively.
    Named(Vec<String>),
    /// A glob over variable names: `*` matches any run of characters,
    /// `?` matches exactly one, everything else is literal (brackets have
    /// no special meaning), case-sensitive.
    Pattern(String),
    /// The diagnostics block: the per-step diagnostics variables, appended
    /// to the run's schema when the run requests the diagnostics. The
    /// schema carries the block only for a run that requested it, so this
    /// selection resolves to the block's slots in the freeze.
    Diagnostics,
}

/// The reporting frequency of a selection. The `Timestep` frequency is one
/// row per step, the recorder's own shape; the calendar periods reduce the
/// step stream through a `PeriodReducer`, each variable by its declared
/// aggregation. Every non-timestep variant is externally tagged in TOML
/// with its snake_case name, so a config carries `"hourly"`,
/// `{ minutes = 15 }` and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frequency {
    /// One row per step: no reduction.
    #[default]
    Timestep,
    /// Sub-hourly periods of `n` minutes: `n` divides the hour, the period
    /// is a whole multiple of the timestep, and the periods start on the
    /// local clock hour.
    Minutes(NonZeroU32),
    /// Calendar hours in the naive local wall clock.
    Hourly,
    /// Calendar days in the naive local wall clock.
    Daily,
    /// Calendar months in the naive local wall clock.
    Monthly,
    /// Calendar years in the naive local wall clock.
    Annual,
    /// One row covering the whole run.
    RunPeriod,
}

impl Frequency {
    /// The frequency's own checks against the run's time resolution: the
    /// checks the configuration's validate runs for every report whose
    /// frequency is not the default. `Minutes(n)` requires `n` to divide
    /// the hour; every calendar period must be a whole multiple of the
    /// timestep, so a period holds a whole number of steps and the steps
    /// tile it exactly.
    ///
    /// # Errors
    ///
    /// A `Minutes(n)` whose `n` does not divide 60 (the value and the rule
    /// named), and a calendar period that is not a whole multiple of
    /// `time_res`. Months and years are whole numbers of days, so for them
    /// the check is that the timestep divides a day.
    pub fn validate(self, time_res: Duration) -> Result<(), ConfigError> {
        let step = time_res.num_seconds();
        let reject = |period_s: i64, name: &str| {
            Err(ConfigError::Validation(format!(
                "frequency {name}: the period ({period_s} s) is not a whole \
                 multiple of the time_res ({step} s)"
            )))
        };
        match self {
            Self::Timestep | Self::RunPeriod => Ok(()),
            Self::Minutes(n) => {
                let n = n.get();
                if 60 % n != 0 {
                    return Err(ConfigError::Validation(format!(
                        "frequency Minutes({n}) is not a valid reporting \
                         frequency: n must divide the hour (60)"
                    )));
                }
                let period_s = i64::from(n) * 60;
                if period_s % step != 0 {
                    reject(period_s, &format!("Minutes({n})"))
                } else {
                    Ok(())
                }
            }
            Self::Hourly => {
                if 3600 % step != 0 {
                    reject(3600, "Hourly")
                } else {
                    Ok(())
                }
            }
            Self::Daily => {
                if 86_400 % step != 0 {
                    reject(86_400, "Daily")
                } else {
                    Ok(())
                }
            }
            Self::Monthly | Self::Annual => {
                if 86_400 % step != 0 {
                    Err(ConfigError::Validation(format!(
                        "frequency {}: every calendar period is a whole number \
                         of days, so the time_res ({step} s) must divide a day \
                         (86 400 s)",
                        if matches!(self, Self::Monthly) {
                            "Monthly"
                        } else {
                            "Annual"
                        }
                    )))
                } else {
                    Ok(())
                }
            }
        }
    }
}

/// Where a report's batches go (`plan.md` 2.2). `Callback` arrives with the
/// Python-attach entry; every variant this entry adds can run.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Destination {
    /// Every flushed batch is retained in memory: the report's frame.
    Memory,
    /// Stream to a Parquet file, published at the run's end.
    Parquet {
        path: PathBuf,
        #[serde(default)]
        overwrite: bool,
    },
    /// Stream to a CSV file, published at the run's end.
    Csv {
        path: PathBuf,
        #[serde(default)]
        overwrite: bool,
    },
    /// The batch callback: every built batch is handed to the attached
    /// callback, in flush order, and nothing is retained. As a config
    /// value it is the serialisable marker a run's provenance records for
    /// a report whose batches go to the attached callback.
    Callback,
}

impl Destination {
    /// The file path of a file destination; `None` for [`Destination::Memory`]
    /// and [`Destination::Callback`].
    #[must_use]
    pub fn path(&self) -> Option<&PathBuf> {
        match self {
            Destination::Memory | Destination::Callback => None,
            Destination::Parquet { path, .. } | Destination::Csv { path, .. } => Some(path),
        }
    }
}

/// One report request: what a run records and where it goes (`plan.md`
/// 2.2). A run declares the reports it wants and each one's destination;
/// nothing is recorded or written that no report requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportSpec {
    /// The report's name, unique within a config.
    pub name: String,
    /// What the report selects.
    pub selection: Selection,
    /// The reporting frequency.
    #[serde(default)]
    pub frequency: Frequency,
    /// Where the report's batches go.
    pub destination: Destination,
}

/// The generated-schedule family's per-dwelling behavioral diversity: on
/// (the default), every no-CSV dwelling's generated schedule is
/// diversified under its own scenario-mixed per-dwelling key (the
/// presence timing, the occupancy level, the appliance diversity factors
/// and the water-draw timing and level; the parameter table and its
/// provenance live on `hares_types::diversity`); off restores the shared
/// default-profile columns every no-CSV home used to copy. A schedule
/// CSV is never diversified whatever the setting: the layer is the
/// generated family's alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleDiversity {
    /// The diversified generated schedule (the default).
    #[default]
    On,
    /// The pre-diversity behavior: every no-CSV home runs the same
    /// default-profile columns.
    Off,
}

impl ScheduleDiversity {
    /// Whether the diversity layer applies.
    #[must_use]
    pub fn is_on(self) -> bool {
        self == Self::On
    }
}

/// The declared grid service: the nominal frequency, baseline voltage,
/// residential electrical service topology, and optional whole-site export
/// ceiling of the utility connection.
///
/// This is the single source of truth for the service's nominal
/// frequency: [`hares_types::GridState::nominal_frequency_hz`] carries it
/// at runtime, and the instantaneous frequency a disturbance sets never
/// overwrites it. The two nominal services of IEC 60038 (50 Hz and 60 Hz)
/// are the accepted values; a non-standard nominal is not a service a
/// premise simulation should be fed.
///
/// The `service` field describes the electrical topology (phase, nominal
/// voltages, ampacity rules). It is optional: absent, the 60 Hz service
/// still resolves to the North American split-phase default through
/// [`Self::resolved_service`], so existing configs keep their behavior.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GridServiceConfig {
    /// Declared nominal grid service frequency (Hz): 50.0 or 60.0.
    /// Default: 60.0.
    pub frequency_hz: f64,
    /// Declared baseline utility service voltage (pu) in `[0.5, 1.5]`.
    /// Default: 1.0.
    pub voltage_pu: f64,
    /// The residential electrical service topology: a preset name or an
    /// explicit table. Absent keeps the connection undeclared, and
    /// [`Self::resolved_service`] supplies the North American split-phase
    /// default. Default: `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<ElectricalService>,
    /// Declared site-level active-power export ceiling (W), the
    /// grid-connection agreement's limit on the whole premise's net export.
    /// `Some(0.0)` is strict zero-export; `None` leaves the site uncapped.
    /// A DC-coupled hybrid still uses the coordinated pipeline when this is
    /// `None`. Default: `None`.
    pub site_export_limit_w: Option<f64>,
}

impl Default for GridServiceConfig {
    fn default() -> Self {
        Self {
            frequency_hz: 60.0,
            voltage_pu: 1.0,
            service: None,
            site_export_limit_w: None,
        }
    }
}

impl GridServiceConfig {
    /// Every check on the declared grid service, run by
    /// [`SimulationConfig::validate`] so the service is validated on every
    /// surface that validates a config.
    ///
    /// # Errors
    ///
    /// A `frequency_hz` that is not exactly 50.0 or 60.0 Hz (the IEC 60038
    /// nominal services), a `voltage_pu` that is not finite and in
    /// `[0.5, 1.5]` pu, a declared `service` that fails
    /// [`ElectricalService::validate`], or a site export limit that is
    /// negative or non-finite.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.frequency_hz != 50.0 && self.frequency_hz != 60.0 {
            return Err(ConfigError::Validation(format!(
                "simulation.grid.frequency_hz must be exactly 50.0 or 60.0 Hz (the IEC 60038 \
                 nominal services), got {}: an off-nominal disturbance is a runtime event, set \
                 it with Dwelling::set_frequency()",
                self.frequency_hz
            )));
        }
        if !(self.voltage_pu.is_finite() && (0.5..=1.5).contains(&self.voltage_pu)) {
            return Err(ConfigError::Validation(format!(
                "simulation.grid.voltage_pu must be finite and in [0.5, 1.5] pu, got {}: a \
                 utility outage is a runtime event, set it with Dwelling::set_grid_voltage(0.0)",
                self.voltage_pu
            )));
        }
        if let Some(service) = &self.service {
            service
                .validate()
                .map_err(|err| ConfigError::Validation(err.to_string()))?;
        }
        if let Some(limit_w) = self.site_export_limit_w
            && !(limit_w.is_finite() && limit_w >= 0.0)
        {
            return Err(ConfigError::Validation(format!(
                "simulation.grid.site_export_limit_w must be finite and non-negative (W) \
                 (0.0 is strict zero-export), got {limit_w}"
            )));
        }
        Ok(())
    }

    /// Config-level resolution helper returning the service declared directly
    /// on this grid configuration: `service` when present, else the North
    /// American `120/240 V` split-phase default. A built dwelling instead owns
    /// a live service resolved from this declaration or its HPXML panel, and
    /// later runtime mutations do not rewrite this configuration value.
    #[must_use]
    pub fn resolved_service(&self) -> ElectricalService {
        self.service
            .unwrap_or_else(ElectricalService::north_america_split_phase)
    }
}

/// Whether the run honours the home's HPXML daylight-saving declaration.
///
/// The home's `<Site><DSTObserved>` element (and its date extension) is the
/// model's own statement of whether its schedules follow the civil clock
/// through daylight saving. `Hpxml` (the default) applies it unless an
/// explicit [`SimulationConfig::civil_timezone`] supplies the civil clock;
/// `Off` runs every schedule on local standard time whatever the file
/// declares, the like-for-like setting for a comparison whose reference tool
/// ignores `<DSTObserved>`. `Off` together with `civil_timezone` is a
/// contradiction: that zone's civil clock already carries daylight saving,
/// so `validate` refuses the pair rather than silently preferring one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaylightSavingMode {
    /// Apply the home's HPXML `<DSTObserved>` declaration (the default).
    #[default]
    Hpxml,
    /// Ignore HPXML daylight saving: every schedule runs on local standard
    /// time.
    Off,
}

/// The physics fidelity profile a run executes.
///
/// `Accurate` is the default: the exact two-sided TARP interior convection,
/// exact-minus-linear T^4 StarMesh interior longwave and dynamic ISO 15099
/// window interior convection. `Fast` is an explicit opt-in to the
/// provisional legacy-simplified wiring inside the same solver (frozen
/// ASHRAE Simple interior films, 293.15 K linearized StarMesh longwave,
/// static U-factor window film, slab-only linear injection and no per-step
/// projection). It is unadvertised: the committed measured validation
/// envelope records legitimate cases above the pre-registered ceilings, so
/// Fast makes no BESTEST, A3, EnergyPlus-parity, or performance claim (see
/// `docs/validation.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicsProfile {
    /// The exact default profile.
    #[default]
    Accurate,
    /// The explicit provisional simplified profile.
    Fast,
}

impl PhysicsProfile {
    /// The label of the default profile.
    pub const DEFAULT_LABEL: &'static str = Self::Accurate.as_str();

    /// The profile's stable `snake_case` label as TOML and JSON spell it.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Accurate => "accurate",
            Self::Fast => "fast",
        }
    }
}

impl fmt::Display for PhysicsProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for PhysicsProfile {
    type Err = String;

    /// Parses the profile labels `Display` writes: the error names every
    /// accepted token.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "accurate" => Ok(Self::Accurate),
            "fast" => Ok(Self::Fast),
            other => Err(format!(
                "unknown physics profile {other:?}: valid values are \"accurate\" and \"fast\""
            )),
        }
    }
}

/// Simulation configuration controlling temporal loop, output, and RNG.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationConfig {
    /// Simulation start time as **local wall-clock time**.
    ///
    /// HARES uses `.hour()`, `.weekday()`, `.month()` directly from this
    /// timestamp for schedule evaluation and daily profiles. Only the
    /// wall-clock digits matter -- the `FixedOffset` is carried but ignored
    /// unless `civil_timezone` is set for DST-aware reinterpretation.
    ///
    /// Pass the intended local hour: if you mean noon Denver, use `12:00`
    /// (with any offset), not `19:00 UTC`.
    pub start_time: DateTime<FixedOffset>,
    /// Total simulation length in seconds.
    #[serde(with = "duration_seconds")]
    pub duration: Duration,
    /// Timestep size in seconds (default: 60 s).
    #[serde(default = "default_time_res", with = "duration_seconds")]
    pub time_res: Duration,
    /// The run's reports: what each records and where it goes. Every
    /// selected variable is recorded for every timestep; a `Memory`
    /// destination retains the batches in memory, a `Parquet` or `Csv`
    /// destination streams them to a file published at the run's end, and
    /// a run with no reports records nothing.
    #[serde(default)]
    pub reports: Vec<ReportSpec>,
    /// Whether the run requests the diagnostics report: the per-step
    /// diagnostics variables, declared in the catalogue and appended to
    /// the run's schema. Without it a run records no diagnostics variable
    /// and pays nothing for them (default: false).
    #[serde(default)]
    pub diagnostics: bool,
    /// Whether the run requests the run metrics (default: false). Without
    /// the request the run builds no metrics input plan and no accumulator,
    /// feeds nothing per step, and its result carries no metrics. With it,
    /// a fixed metrics input plan freezes from the catalogue, independent
    /// of the reports, and the accumulator is fed per step from the row
    /// plan's producer slots.
    #[serde(default)]
    pub metrics: bool,
    /// Rows per Arrow RecordBatch flush (default: 10 000).
    #[serde(default = "default_output_chunk_size")]
    pub output_chunk_size: usize,
    /// The memory reports' soft row cap (default: none). When set, every
    /// `Memory`-destination report whose run projects more rows than the
    /// cap fails validation, naming the report, the projection and the
    /// remediation: stream the report to a `Parquet` or `Csv`
    /// destination, attach a callback, or raise the cap. A period
    /// frequency's rows are a reduction of the same per-step stream, so
    /// the run's own step count bounds the projection; the cap never
    /// clips data, it refuses the run that would pay the retention.
    #[serde(default)]
    pub max_memory_rows: Option<usize>,
    /// Optional global thermostat deadband in Celsius for comfort metrics.
    #[serde(default)]
    pub setpoint_deadband_c: Option<f64>,
    /// Minimum HVAC runtime fraction for a seasonal COP to be reported
    /// (default [`DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION`]). A heating or
    /// cooling season whose active steps are below this fraction of the
    /// run's steps reports no COP rather than a standby-dominated value.
    #[serde(default = "default_metrics_min_hvac_runtime_fraction")]
    pub metrics_min_hvac_runtime_fraction: f64,
    /// Minimum HVAC delivered energy in joules for a seasonal COP to be
    /// reported (default [`DEFAULT_METRICS_MIN_HVAC_DELIVERED_J`], 3.6 MJ =
    /// 1.0 kWh). A season that delivers less than this reports no COP.
    #[serde(default = "default_metrics_min_hvac_delivered_j")]
    pub metrics_min_hvac_delivered_j: f64,
    /// Master RNG seed for reproducibility (default: 0).
    #[serde(default)]
    pub master_seed: u64,
    /// The run's scenario seed (default: none). A declared scenario mixes
    /// its id into every per-dwelling stream key's spare bytes (the
    /// scenario-mixed master key): two scenarios under one master seed
    /// draw disjoint streams, a declared scenario 0 is not the absent
    /// scenario, and the absent scenario keeps the scenario-less
    /// derivation's exact bytes. The mix reaches every surface inside
    /// the per-dwelling key (the dwelling's own stream, the built-in EV
    /// drivers' streams, every event-load interior); the identity-keyed
    /// surfaces (an unspecified-seed noisy source's keystream key, the
    /// registry EV driver's key material) key on identity alone and are
    /// outside the scenario's reach: two scenarios share such a keystream
    /// only when both dwellings address the same building id, different
    /// building ids deriving different keys. The scope the RNG contract
    /// docs name.
    #[serde(default)]
    pub scenario_seed: Option<u64>,
    /// The generated-schedule family's behavioral diversity (default:
    /// on). On, every no-CSV dwelling's generated schedule carries its
    /// own behavioral draws under the dwelling's scenario-mixed key: the
    /// presence timing's shift, the occupancy level's scale, the
    /// appliance end uses' diversity factors and the water-draw timing
    /// and level. Off, every no-CSV home runs the same default-profile
    /// columns. A schedule CSV is never diversified whatever the
    /// setting; the draws' parameter table and its provenance record
    /// (the 301 Addendum C central profiles, the EULP report the
    /// fleet-aggregate acceptance is stated against) live on
    /// `hares_types::diversity` and the schedule-sources doc.
    #[serde(default)]
    pub schedule_diversity: ScheduleDiversity,
    /// IANA timezone for civil-time schedule indexing (e.g. "America/Denver").
    /// When set, occupancy schedules and utility rates are indexed by civil
    /// (wall-clock) time including DST transitions. Weather indexing is
    /// unaffected. The string is validated as an IANA zone name by
    /// [`Self::validate`] and resolved into the run's daylight-saving rule
    /// eagerly, so an unresolvable name fails at validation, not at runtime.
    #[serde(default)]
    pub civil_timezone: Option<String>,
    /// Whether the run applies the home's HPXML daylight-saving declaration
    /// (`hpxml`, the default) or ignores it and runs every schedule on local
    /// standard time (`off`). A run that sets both this to `off` and
    /// [`Self::civil_timezone`] is refused by [`Self::validate`] as a
    /// contradiction.
    #[serde(default)]
    pub daylight_saving: DaylightSavingMode,
    /// Explicit site-location override. Any field set here takes precedence
    /// over both the HPXML `Site` element and the weather file's embedded
    /// metadata during site-location resolution (see
    /// [`crate::site_location`]). Mismatches with the other sources are
    /// warned about but honoured — this is the deliberate escape hatch for
    /// specifying coordinates/timezone explicitly. External weather
    /// (`WeatherInput::External`) owns its explicit site location instead and
    /// rejects a non-empty override.
    #[serde(default)]
    pub site_location: SiteLocationOverride,
    /// Most consecutive steps one equipment's step may fail before the run
    /// errors (default [`DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES`]).
    ///
    /// A failed step is rolled back: its port contributions are removed, it
    /// is counted in `RunHealth::port_rollbacks` and logged as a warning, and
    /// the step continues without that equipment. A failure that repeats on
    /// the next step comes from the equipment's state or configuration, not
    /// from one step's inputs, and would leave the equipment dead for the
    /// rest of the run, so the step after this many consecutive failures of
    /// one equipment returns an error naming it. `0` tolerates no failure.
    #[serde(default = "default_max_consecutive_step_failures")]
    pub max_consecutive_step_failures: u32,
    /// The run's health policy: which counted health events escalate to a
    /// run failure. The empty policy (the default) changes no run: every
    /// event stays counted and nothing escalates.
    #[serde(default)]
    pub health_policy: HealthPolicy,
    /// Which hour's record the run's first hour interpolates from, when
    /// the weather file is hourly and the step is shorter than an hour:
    /// hour 24 of the run's first day (`hour24`, the default, EnergyPlus's
    /// own) or hour 1 (`hour1`). The option only affects the first hour of
    /// the first day in the entire run period; every later day boundary
    /// reads the previous day's hour 24, and the same interpolation is
    /// used for repeated warm-up days. No effect at an hourly step or over
    /// a sub-hourly file (the records are read directly).
    #[serde(default)]
    pub first_hour_interpolation: FirstHour,
    /// Whether the weather file is a typical (TMY-style) year or an
    /// actual one (`typical`, the default, or `actual`): EnergyPlus's
    /// RunPeriod "Treat Weather as Actual", which defaults to No. The
    /// rule decides which records a step reads: a typical file is
    /// addressed by month, day and hour whatever its years (a run past
    /// Dec 31 wraps to Jan 1 of the file, and a Feb 29 the file has no
    /// records for is not simulated); an actual-year run must lie inside
    /// the file's own dated records.
    #[serde(default)]
    pub weather_year: WeatherYear,
    /// The run's warm-up: disabled, or a converging warm-up governed by the
    /// EnergyPlus warm-up convergence criteria (the default:
    /// `WarmupConfig::default()`, tolerances 0.4 delta C and 0.04, at least
    /// 1 and at most 25 warm-up days). Each warm-up day repeats the run's
    /// first day and the criteria compare every zone's daily temperature
    /// extremes and daily peak HVAC delivery day over day.
    #[serde(default)]
    pub warmup: Warmup,
    /// The declared grid service: the nominal frequency and baseline
    /// voltage the environment's grid state derives from. Default: the
    /// 60 Hz / 1.0 pu service.
    #[serde(default)]
    pub grid: GridServiceConfig,
    /// Whether an envelope construction table (LUT) lookup that cannot
    /// select a construction fails the build instead of relaxing to a
    /// fallback with a structured warning (default: `false`).
    ///
    /// On (`true`), a supplied construction/finish/insulation filter that
    /// matches no row, an ambiguous candidate set, a minimal-R request that
    /// would discard matched filters, an unknown boundary name, and an
    /// unresolved construction name all fail assembly naming the HPXML
    /// boundary. Off (`false`), those paths keep the legacy fallback and
    /// report a structured `envelope` warning so the run is auditable. A
    /// missing material stack and a non-finite declared R-value fail closed
    /// in both modes.
    #[serde(default)]
    pub strict_envelope_lut: bool,
    /// The physics fidelity profile the run executes (default: `accurate`).
    ///
    /// `accurate` runs the exact interior-exchange physics; `fast` is an
    /// explicit provisional opt-in whose committed measured validation
    /// envelope records legitimate cases above the pre-registered ceilings,
    /// so it makes no BESTEST, A3, EnergyPlus-parity, or performance claim.
    /// The value always serialises so a persisted config or manifest names its
    /// profile explicitly. See `docs/validation.md` for the profile matrix and
    /// measured validation summary.
    #[serde(default)]
    pub physics_profile: PhysicsProfile,
}

/// Default for [`SimulationConfig::max_consecutive_step_failures`]: one
/// isolated failure is tolerated, so a single step's input excursion does
/// not end a long run, while the second consecutive failure of the same
/// equipment, which the rollback cannot clear, ends it.
pub const DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES: u32 = 1;

/// The config's fields as the input schema publishes them: the serde
/// field names, types, defaults and per-field bounds, derived from a
/// sample instance every field set (so an `Option`'s key never skips) and
/// the metadata rows beside this definition.
impl hares_types::DescribeFields for SimulationConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{FieldMeta, describe, field_schema};
        let sample = SimulationConfig {
            start_time: DateTime::parse_from_rfc3339("2023-01-01T00:00:00Z")
                .expect("a valid sample start time"),
            duration: Duration::hours(48),
            time_res: default_time_res(),
            reports: vec![ReportSpec {
                name: "sample".to_string(),
                selection: Selection::Verbosity(2),
                frequency: Default::default(),
                destination: Destination::Memory,
            }],
            diagnostics: false,
            metrics: false,
            output_chunk_size: default_output_chunk_size(),
            max_memory_rows: Some(2_880_000),
            setpoint_deadband_c: Some(1.0),
            metrics_min_hvac_runtime_fraction: DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            master_seed: 0,
            scenario_seed: None,
            schedule_diversity: ScheduleDiversity::default(),
            civil_timezone: Some("America/Denver".to_string()),
            daylight_saving: DaylightSavingMode::default(),
            site_location: SiteLocationOverride::sample(),
            max_consecutive_step_failures: DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: HealthPolicy::sample(),
            first_hour_interpolation: FirstHour::default(),
            weather_year: WeatherYear::default(),
            warmup: Warmup::default(),
            grid: GridServiceConfig {
                service: Some(ElectricalService::north_america_split_phase()),
                ..GridServiceConfig::default()
            },
            strict_envelope_lut: false,
            physics_profile: PhysicsProfile::Accurate,
        };
        let mut fields = describe(
            &sample,
            &[
                (
                    "start_time",
                    FieldMeta {
                        description: Some("the simulation's start, local wall-clock time"),
                        ..Default::default()
                    },
                ),
                (
                    "duration",
                    FieldMeta {
                        description: Some("the simulation's length in seconds"),
                        ..Default::default()
                    },
                ),
                (
                    "time_res",
                    FieldMeta {
                        description: Some("the timestep's length in seconds"),
                        ..Default::default()
                    },
                ),
                (
                    "reports",
                    FieldMeta {
                        description: Some("the run's reports: what each records and where it goes"),
                        ..Default::default()
                    },
                ),
                (
                    "diagnostics",
                    FieldMeta {
                        description: Some("whether the run requests the diagnostics report"),
                        ..Default::default()
                    },
                ),
                (
                    "metrics",
                    FieldMeta {
                        description: Some("whether the run requests the run metrics"),
                        ..Default::default()
                    },
                ),
                (
                    "output_chunk_size",
                    FieldMeta {
                        description: Some("rows per Arrow RecordBatch flush"),
                        ..Default::default()
                    },
                ),
                (
                    "max_memory_rows",
                    FieldMeta {
                        description: Some(
                            "the memory reports' soft row cap: a Memory report over it fails \
                             validation with the remediation named",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "setpoint_deadband_c",
                    FieldMeta {
                        description: Some(
                            "the global thermostat deadband in Celsius for comfort metrics",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "metrics_min_hvac_runtime_fraction",
                    FieldMeta {
                        bounds: Some(hares_types::Bounds {
                            min: Some(0.0),
                            max: Some(1.0),
                            ..Default::default()
                        }),
                        description: Some(
                            "the minimum HVAC runtime fraction, in [0.0, 1.0], for a \
                             seasonal COP to be reported; below it the season reports no COP",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "metrics_min_hvac_delivered_j",
                    FieldMeta {
                        unit: Some("J"),
                        bounds: Some(hares_types::Bounds {
                            min: Some(0.0),
                            max: None,
                            ..Default::default()
                        }),
                        description: Some(
                            "the minimum HVAC delivered energy in joules, >= 0.0, for a \
                             seasonal COP to be reported; below it the season reports no COP",
                        ),
                    },
                ),
                (
                    "master_seed",
                    FieldMeta {
                        description: Some("the master RNG seed for reproducibility"),
                        ..Default::default()
                    },
                ),
                (
                    "scenario_seed",
                    FieldMeta {
                        description: Some(
                            "the run's scenario seed, mixed into every per-dwelling stream key; \
                             absent keeps the scenario-less derivation",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "schedule_diversity",
                    FieldMeta {
                        description: Some(
                            "the generated-schedule family's behavioral diversity: \"on\" (the \
                             default) draws every no-CSV home's own presence timing, occupancy \
                             level, appliance factors and water timing under its scenario-mixed \
                             key; \"off\" runs every no-CSV home on the same default-profile \
                             columns; a schedule CSV is never diversified",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "civil_timezone",
                    FieldMeta {
                        description: Some("the IANA timezone for civil-time schedule indexing"),
                        ..Default::default()
                    },
                ),
                (
                    "daylight_saving",
                    FieldMeta {
                        description: Some(
                            "whether the run applies the home's HPXML daylight-saving \
                             declaration (\"hpxml\", the default) or ignores it and runs every \
                             schedule on local standard time (\"off\")",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "site_location",
                    FieldMeta {
                        description: Some(
                            "the explicit site-location override; any set field wins over HPXML and the weather header",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "max_consecutive_step_failures",
                    FieldMeta {
                        description: Some(
                            "the consecutive failed steps one equipment tolerates before the run errors",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "health_policy",
                    FieldMeta {
                        description: Some("which counted health events escalate to a run failure"),
                        ..Default::default()
                    },
                ),
                (
                    "first_hour_interpolation",
                    FieldMeta {
                        description: Some(
                            "which hour's record the run's first hour interpolates from (hour24 or hour1)",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "weather_year",
                    FieldMeta {
                        description: Some(
                            "whether the weather file is a typical (TMY-style) year or an actual one (typical or actual)",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "warmup",
                    FieldMeta {
                        description: Some(
                            "the run's warm-up: \"disabled\", or a [warmup] table of the \
                             EnergyPlus convergence criteria (temperature_tolerance_c, \
                             loads_tolerance, min_days, max_days); the default converges",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "grid",
                    FieldMeta {
                        description: Some(
                            "the declared grid service: nominal frequency (50.0 or 60.0 Hz), \
                             baseline voltage in [0.5, 1.5] pu, and the optional electrical \
                             service (a preset name or an explicit phase/voltage/ampacity table)",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "strict_envelope_lut",
                    FieldMeta {
                        description: Some(
                            "whether an envelope construction-table lookup that cannot select \
                             a construction fails the build instead of relaxing to a fallback \
                             with a structured warning",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "physics_profile",
                    FieldMeta {
                        description: Some(
                            "the physics fidelity profile: \"accurate\" (the default) runs \
                             the exact two-sided TARP interior convection, exact-minus-linear \
                             T^4 StarMesh interior longwave and dynamic ISO 15099 window \
                             interior convection; \"fast\" is a provisional, explicitly \
                             opt-in legacy-simplified profile (frozen ASHRAE Simple interior \
                             films, 293.15 K linearized StarMesh longwave, static U-factor \
                             window film, slab-only linear injection and no per-step projection) \
                             with no BESTEST, A3, EnergyPlus-parity, or performance claim; \
                             the committed measured validation envelope records legitimate \
                             cases above the pre-registered ceilings. See docs/validation.md",
                        ),
                        ..Default::default()
                    },
                ),
            ],
        );
        // The value types the serialisation cannot distinguish: an
        // Option<String>'s sample is a string, a duration's a number of
        // seconds, the start's an RFC 3339 timestamp.
        for field in &mut fields {
            match field.name.as_str() {
                "start_time" => field.value_type = hares_types::ValueType::Timestamp,
                "duration" | "time_res" => {
                    field.value_type = hares_types::ValueType::DurationSeconds
                }
                _ => {}
            }
        }
        let _ = field_schema;
        fields
    }
}

/// The run's health policy: which counted health events escalate to a run
/// failure, and which stay counted. The empty policy (the default) keeps
/// every event counted and nothing escalated, so a run built without one
/// behaves exactly as a run without a policy field would; a limit set
/// here fails the run at the first count that crosses it.
///
/// A partial table is legal (`#[serde(default, deny_unknown_fields)]`):
/// every field left unset keeps its side effect off.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HealthPolicy {
    /// The port-rollback run total the run fails at crossing: `None`
    /// keeps rollbacks counted only.
    #[serde(default)]
    pub max_port_rollbacks: Option<u64>,
    /// The rejected-control-signal run total the run fails at crossing:
    /// `None` keeps rejections counted only.
    #[serde(default)]
    pub max_rejected_control_signals: Option<u64>,
    /// The clamped-action run total the run fails at crossing: `None`
    /// keeps clamps counted only.
    #[serde(default)]
    pub max_clamped_actions: Option<u64>,
    /// The curve-index-clamp run total the run fails at crossing: `None`
    /// keeps clamps counted only.
    #[serde(default)]
    pub max_curve_index_clamps: Option<u64>,
    /// Whether a warm-up that ends without converging fails the run.
    #[serde(default)]
    pub require_warmup_convergence: bool,
}

/// The policy's fields as the input schema publishes them.
impl hares_types::DescribeFields for HealthPolicy {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{FieldMeta, describe};
        describe(
            &Self::sample(),
            &[
                (
                    "max_port_rollbacks",
                    FieldMeta {
                        description: Some("the port-rollback run total the run fails at crossing"),
                        ..Default::default()
                    },
                ),
                (
                    "max_rejected_control_signals",
                    FieldMeta {
                        description: Some(
                            "the rejected-control-signal run total the run fails at crossing",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "max_clamped_actions",
                    FieldMeta {
                        description: Some("the clamped-action run total the run fails at crossing"),
                        ..Default::default()
                    },
                ),
                (
                    "max_curve_index_clamps",
                    FieldMeta {
                        description: Some(
                            "the curve-index-clamp run total the run fails at crossing",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "require_warmup_convergence",
                    FieldMeta {
                        description: Some(
                            "whether a warm-up that ends without converging fails the run",
                        ),
                        ..Default::default()
                    },
                ),
            ],
        )
    }
}

impl HealthPolicy {
    /// A sample instance every field set: the `DescribeFields` derive's
    /// serialisation input.
    #[must_use]
    pub fn sample() -> Self {
        Self {
            max_port_rollbacks: Some(10),
            max_rejected_control_signals: Some(10),
            max_clamped_actions: Some(10),
            max_curve_index_clamps: Some(10),
            require_warmup_convergence: false,
        }
    }

    /// The policy that rejects an evaluation on its first counted event:
    /// every limit `Some(0)` and warm-up convergence required.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            max_port_rollbacks: Some(0),
            max_rejected_control_signals: Some(0),
            max_clamped_actions: Some(0),
            max_curve_index_clamps: Some(0),
            require_warmup_convergence: true,
        }
    }

    /// The counter limit the policy sets for `event`, if any. The warm-up
    /// non-convergence is not a counter: its requirement is
    /// [`Self::require_warmup_convergence`], so this returns `None` for it.
    #[must_use]
    pub fn limit_for(&self, event: hares_types::HealthEvent) -> Option<u64> {
        match event {
            hares_types::HealthEvent::PortRollback => self.max_port_rollbacks,
            hares_types::HealthEvent::RejectedControlSignal => self.max_rejected_control_signals,
            hares_types::HealthEvent::ClampedAction => self.max_clamped_actions,
            hares_types::HealthEvent::CurveIndexClamp => self.max_curve_index_clamps,
            hares_types::HealthEvent::WarmupNotConverged => None,
        }
    }
}

fn default_max_consecutive_step_failures() -> u32 {
    DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES
}

/// The default warm-up temperature tolerance [delta C]: EnergyPlus's
/// `Temperature Convergence Tolerance Value` default
/// (`idd/Energy+.idd.in:543-548`, Building field N3, `\units deltaC`,
/// `\default .4`, allowed `(0, 0.5]`).
pub const DEFAULT_TEMPERATURE_TOLERANCE_C: f64 = 0.4;

/// The default warm-up loads tolerance (a fraction, not watts): EnergyPlus's
/// `Loads Convergence Tolerance Value` default
/// (`idd/Energy+.idd.in:536-542`, Building field N2, `\default .04`,
/// allowed `(0, 0.5]`).
pub const DEFAULT_LOADS_TOLERANCE: f64 = 0.04;

/// The default minimum warm-up day count: EnergyPlus's
/// `Minimum Number of Warmup Days` default
/// (`idd/Energy+.idd.in:569-575`, Building field N5, `\default 1`).
pub const DEFAULT_MIN_WARMUP_DAYS: u32 = 1;

/// The default maximum warm-up day count: EnergyPlus's
/// `Maximum Number of Warmup Days` default
/// (`idd/Energy+.idd.in:562-568`, Building field N4, `\default 25`; the IDD
/// note says the value "should NOT be set less than 25").
pub const DEFAULT_MAX_WARMUP_DAYS: u32 = 25;

/// The run's warm-up: disabled, or a converging warm-up governed by the
/// EnergyPlus warm-up convergence criteria
/// (`vendors/EnergyPlus/src/EnergyPlus/HeatBalanceManager.cc:3309-3430`,
/// `CheckWarmupConvergence`). Each warm-up day repeats the run's first day;
/// after each day every zone's four day-over-day residuals are compared:
/// the daily maximum and the daily minimum zone air temperature against
/// `temperature_tolerance_c`, and the daily peak HVAC heating and cooling
/// delivered to the zone against `loads_tolerance` with EnergyPlus's 100 W
/// floor (`:3320`) and 1e-4 W pass-through (`:3350`, `:3366`). Warm-up ends
/// when every zone's checks pass on a day at or after `min_days`, or at
/// `max_days` days, whichever comes first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Warmup {
    /// No warm-up: the run starts from the construction's initial state and
    /// the run health's warm-up outcome stays `Disabled`.
    Disabled,
    /// Warm up by the EnergyPlus criteria with the given configuration.
    Converge(WarmupConfig),
}

impl Default for Warmup {
    fn default() -> Self {
        Self::Converge(WarmupConfig::default())
    }
}

impl Warmup {
    /// The warm-up configuration when the warm-up converges; `None` when
    /// disabled.
    #[must_use]
    pub fn config(&self) -> Option<&WarmupConfig> {
        match self {
            Self::Disabled => None,
            Self::Converge(config) => Some(config),
        }
    }
}

impl Serialize for Warmup {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Disabled => serializer.serialize_str("disabled"),
            Self::Converge(config) => config.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Warmup {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WarmupVisitor;

        impl<'de> Visitor<'de> for WarmupVisitor {
            type Value = Warmup;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("\"disabled\" or a [warmup] table of the convergence criteria")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "disabled" => Ok(Warmup::Disabled),
                    other => Err(E::custom(format!(
                        "unknown warmup spelling '{other}': the accepted forms are the string \
                         \"disabled\" or a table of the WarmupConfig fields \
                         (temperature_tolerance_c, loads_tolerance, min_days, max_days)"
                    ))),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, access: A) -> Result<Self::Value, A::Error> {
                let config =
                    WarmupConfig::deserialize(de::value::MapAccessDeserializer::new(access))?;
                Ok(Warmup::Converge(config))
            }
        }

        deserializer.deserialize_any(WarmupVisitor)
    }
}

/// The EnergyPlus warm-up convergence criteria: the tolerances and the
/// minimum and maximum warm-up day counts. A partial `[warmup]` table is
/// legal; every field left unset keeps its EnergyPlus default.
///
/// EnergyPlus silently resets the maximum day count when the minimum is
/// greater (`HeatBalanceManager.cc:686-697`); HARES does not substitute
/// values: `validate()` is an error instead.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WarmupConfig {
    /// The day-over-day temperature tolerance [delta C] on the daily maximum
    /// and the daily minimum zone air temperature, every zone. Default
    /// [`DEFAULT_TEMPERATURE_TOLERANCE_C`]; allowed `(0, 0.5]`
    /// (`idd/Energy+.idd.in:543-548`).
    pub temperature_tolerance_c: f64,
    /// The day-over-day loads tolerance (a fraction) on the daily peak HVAC
    /// heating and cooling delivered to the zone, every zone, with
    /// EnergyPlus's 100 W floor on both days' peaks when today's peak exceeds
    /// 1e-4 W (a smaller peak passes). Default [`DEFAULT_LOADS_TOLERANCE`];
    /// allowed `(0, 0.5]` (`idd/Energy+.idd.in:536-542`).
    pub loads_tolerance: f64,
    /// The least warm-up day count: a converged check before this day keeps
    /// running. Default [`DEFAULT_MIN_WARMUP_DAYS`] (`idd/Energy+.idd.in:569-575`).
    pub min_days: u32,
    /// The greatest warm-up day count: warm-up stops here whether or not
    /// every zone converged, and the run continues with the outcome recorded.
    /// Default [`DEFAULT_MAX_WARMUP_DAYS`] (`idd/Energy+.idd.in:562-568`).
    pub max_days: u32,
}

impl Default for WarmupConfig {
    fn default() -> Self {
        Self {
            temperature_tolerance_c: DEFAULT_TEMPERATURE_TOLERANCE_C,
            loads_tolerance: DEFAULT_LOADS_TOLERANCE,
            min_days: DEFAULT_MIN_WARMUP_DAYS,
            max_days: DEFAULT_MAX_WARMUP_DAYS,
        }
    }
}

impl WarmupConfig {
    /// Every check on the warm-up configuration, run by
    /// [`SimulationConfig::validate`] so the criteria are validated on every
    /// surface that validates a config.
    ///
    /// # Errors
    ///
    /// A tolerance outside `(0, 0.5]` (EnergyPlus's IDD bounds for both
    /// fields), a non-finite tolerance, a day count of 0, or a minimum
    /// greater than the maximum.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let tolerance_in_bounds = |name: &str, value: f64| {
            if value.is_finite() && value > 0.0 && value <= 0.5 {
                Ok(())
            } else {
                Err(ConfigError::Validation(format!(
                    "warmup {name} must be in (0, 0.5], got {value}"
                )))
            }
        };
        tolerance_in_bounds("temperature_tolerance_c", self.temperature_tolerance_c)?;
        tolerance_in_bounds("loads_tolerance", self.loads_tolerance)?;
        if self.min_days == 0 || self.max_days == 0 {
            return Err(ConfigError::Validation(format!(
                "warmup day counts must be at least 1, got min_days {}, max_days {}",
                self.min_days, self.max_days
            )));
        }
        if self.min_days > self.max_days {
            return Err(ConfigError::Validation(format!(
                "warmup min_days ({}) must not exceed max_days ({}): EnergyPlus resets the \
                 maximum to the minimum; HARES asks for the day counts it should run",
                self.min_days, self.max_days
            )));
        }
        Ok(())
    }
}

impl SimulationConfig {
    /// Time resolution in seconds as `u32`, for consumers that require a
    /// bounded seconds count (metrics calculators).
    ///
    /// # Errors
    ///
    /// A seconds count outside the `u32` range (negative, or beyond
    /// `u32::MAX`) is an error naming the resolution: falling back to the
    /// 3600 s default would silently rescale every derived metric.
    pub fn time_res_secs_u32(&self) -> Result<u32, ConfigError> {
        u32::try_from(self.time_res.num_seconds()).map_err(|_| {
            ConfigError::Validation(format!(
                "time_res {} s is outside the u32 seconds range the metrics \
                 calculators require",
                self.time_res.num_seconds()
            ))
        })
    }

    /// Parse and validate a `SimulationConfig` from a TOML string.
    pub fn from_toml(s: &str) -> Result<Self, ConfigError> {
        let table: toml::Table = toml::from_str(s)?;
        for key in table.keys() {
            if let Some(message) = removed_key_message(KeyScope::SimulationConfig, key) {
                return Err(ConfigError::Validation(message));
            }
        }
        let cfg: SimulationConfig = toml::from_str(s)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialise the config to a TOML string: [`Self::from_toml`]'s inverse,
    /// so a config built through any surface round-trips the same way.
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string(self)
            .map_err(|err| ConfigError::Validation(format!("serialization error: {err}")))
    }

    /// Every check on the config's fields, run by every construction path:
    /// `from_toml`, the dwelling constructors and the Python binding's
    /// constructor all call this, so a config is validated the same way no
    /// matter which surface built it.
    ///
    /// # Errors
    ///
    /// A duration or resolution that is not positive, a resolution the
    /// duration is not a multiple of, a resolution outside the `u32` seconds
    /// range the metrics calculators require, an out-of-range verbosity or
    /// deadband, an invalid or contradictory civil-time zone, an out-of-range
    /// site-location field, or an invalid declared grid service.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let duration_secs = self.duration.num_seconds();
        if duration_secs <= 0 {
            return Err(ConfigError::Validation(
                "duration must be greater than zero".into(),
            ));
        }

        let time_res_secs = self.time_res.num_seconds();
        if time_res_secs <= 0 {
            return Err(ConfigError::Validation(
                "time_res must be greater than zero".into(),
            ));
        }

        // The report requests: unique names, unique file paths, and a
        // verbosity selection inside the tier range.
        let mut report_names = HashSet::with_capacity(self.reports.len());
        let mut report_paths = HashSet::with_capacity(self.reports.len());
        for report in &self.reports {
            if !report_names.insert(report.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "report name '{}' is not unique: report names must be unique \
                     within SimulationConfig.reports",
                    report.name
                )));
            }
            if let Some(path) = report.destination.path()
                && !report_paths.insert(path.clone())
            {
                return Err(ConfigError::Validation(format!(
                    "report '{}' destination path {} is not unique: two reports \
                     may not name the same file path",
                    report.name,
                    path.display()
                )));
            }
            if let Selection::Verbosity(verbosity) = &report.selection
                && *verbosity > MAX_VERBOSITY
            {
                return Err(ConfigError::Validation(format!(
                    "report '{}' selection verbosity must be 0-{MAX_VERBOSITY}, got {verbosity}",
                    report.name
                )));
            }
        }

        // The memory reports' soft cap: the retention a Memory
        // destination pays is the run's own row stream, projected here
        // from the validated duration and resolution (a period
        // frequency reduces that stream, never multiplies it). Over the
        // cap, the run is refused with the remediation named; the cap
        // never clips data.
        if let Some(cap) = self.max_memory_rows {
            let projected_rows = self.timestep_count();
            for report in &self.reports {
                if matches!(report.destination, Destination::Memory) && projected_rows > cap {
                    return Err(ConfigError::Validation(format!(
                        "report '{}' retains up to {projected_rows} rows in memory over this \
                         run, above the max_memory_rows cap of {cap}: stream the report to a \
                         Parquet or Csv destination, attach a callback, or raise \
                         max_memory_rows",
                        report.name
                    )));
                }
            }
        }

        if duration_secs % time_res_secs != 0 {
            return Err(ConfigError::Validation(format!(
                "duration ({duration_secs}s) must be evenly divisible by time_res ({time_res_secs}s)"
            )));
        }

        // A step shorter than an hour must divide the hour: EnergyPlus
        // allows only timesteps per hour evenly divisible into 60
        // (`idd/Energy+.idd.in:925-936`, 1 to 60 including 1, 2, 3, 4, 5,
        // 6, 10, 12, 15, 20, 30, 60), so every sub-hourly step length
        // below divides 3600 s.
        if time_res_secs < 3600 && 3600 % time_res_secs != 0 {
            return Err(ConfigError::Validation(format!(
                "time_res ({time_res_secs}s) must divide the hour (3600 s): EnergyPlus allows \
                 only timesteps per hour evenly divisible into 60"
            )));
        }

        if let Some(deadband_c) = self.setpoint_deadband_c
            && (!deadband_c.is_finite() || deadband_c < 0.0)
        {
            return Err(ConfigError::Validation(format!(
                "setpoint_deadband_c must be finite and >= 0, got {deadband_c}"
            )));
        }

        if !self.metrics_min_hvac_runtime_fraction.is_finite()
            || !(0.0..=1.0).contains(&self.metrics_min_hvac_runtime_fraction)
        {
            return Err(ConfigError::Validation(format!(
                "metrics_min_hvac_runtime_fraction must be finite and in [0.0, 1.0], got {}",
                self.metrics_min_hvac_runtime_fraction
            )));
        }

        if !self.metrics_min_hvac_delivered_j.is_finite() || self.metrics_min_hvac_delivered_j < 0.0
        {
            return Err(ConfigError::Validation(format!(
                "metrics_min_hvac_delivered_j must be finite and >= 0.0, got {}",
                self.metrics_min_hvac_delivered_j
            )));
        }

        self.time_res_secs_u32()?;

        // The civil-time zone: an explicit IANA name is validated eagerly so a
        // typo fails at config validation, not at runtime construction. An
        // explicit zone and `daylight_saving = "off"` contradict: the zone's
        // civil clock already carries daylight saving, so the pair has no
        // single meaning and is refused rather than silently preferring one.
        if let Some(zone) = &self.civil_timezone {
            if self.daylight_saving == DaylightSavingMode::Off {
                return Err(ConfigError::Validation(format!(
                    "civil_timezone ('{zone}') and daylight_saving = \"off\" contradict: \
                     civil_timezone indexes schedules by that zone's civil clock, which \
                     includes its daylight-saving transitions, while \"off\" disables \
                     daylight saving; drop one setting"
                )));
            }
            if zone.parse::<chrono_tz::Tz>().is_err() {
                return Err(ConfigError::Validation(format!(
                    "civil_timezone must be a valid IANA timezone name (e.g. \
                     \"America/Denver\"), got '{zone}'"
                )));
            }
        }

        self.site_location.validate()?;

        self.grid.validate()?;

        self.warmup
            .config()
            .map_or(Ok(()), WarmupConfig::validate)?;

        Ok(())
    }

    /// Number of timesteps in the simulation.
    #[must_use]
    pub fn timestep_count(&self) -> usize {
        let steps = self.duration.num_seconds() / self.time_res.num_seconds();
        usize::try_from(steps).expect("validated positive timestep count")
    }
}

/// The default `time_res` in seconds, the one default every surface
/// references: the serde default and the Python constructor's signature.
pub const DEFAULT_TIME_RES_SECS: i64 = 60;

/// The default rows-per-batch chunk size, shared by the serde default and
/// the Python constructor's signature.
pub const DEFAULT_OUTPUT_CHUNK_SIZE: usize = 10_000;

/// The default minimum HVAC runtime fraction for a seasonal COP to be
/// reported: 1% of the run's steps. Below it the season is dominated by
/// standby draw and reports no COP.
pub const DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION: f64 = 0.01;

/// The default minimum HVAC delivered energy in joules for a seasonal COP
/// to be reported: 3.6 MJ, i.e. 1.0 kWh. Below it the delivered load is
/// noise relative to standby draw and reports no COP.
pub const DEFAULT_METRICS_MIN_HVAC_DELIVERED_J: f64 = 3_600_000.0;

fn default_metrics_min_hvac_runtime_fraction() -> f64 {
    DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION
}

fn default_metrics_min_hvac_delivered_j() -> f64 {
    DEFAULT_METRICS_MIN_HVAC_DELIVERED_J
}

/// The highest `output_verbosity` a report's `Selection::Verbosity`
/// accepts. Public because every surface that builds a verbosity selection
/// (the fleet's report builder) applies the same bound.
pub const MAX_VERBOSITY: u8 = 8;

fn default_time_res() -> Duration {
    Duration::seconds(DEFAULT_TIME_RES_SECS)
}

fn default_output_chunk_size() -> usize {
    DEFAULT_OUTPUT_CHUNK_SIZE
}

mod duration_seconds {
    use chrono::Duration;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(duration.num_seconds())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let seconds = i64::deserialize(deserializer)?;
        // `Duration::seconds` panics past chrono's millisecond bound; every
        // magnitude later checked in `validate` is reachable only through a
        // value that fits, so surface the overflow as a deserialization error.
        Duration::try_seconds(seconds).ok_or_else(|| {
            serde::de::Error::invalid_value(
                serde::de::Unexpected::Signed(seconds),
                &"a duration within ±292 million years",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::{BusbarRule, ElectricalStandard, ServicePhase};
    use std::path::PathBuf;

    #[test]
    fn removed_key_is_scoped() {
        // The removed key names the Python adapter that holds the weather
        // now, and is removed from the dwelling table only: the same key in
        // another scope stays valid (it was never a key there).
        let replacement = removed_key(KeyScope::DwellingTable, "resample_overrides")
            .expect("the dwelling table's resample_overrides is a removed key");
        assert!(
            replacement.contains("hares.adapters.ochre.hold_weather"),
            "the replacement must point at the Python adapter: {replacement}"
        );
        assert!(
            removed_key(KeyScope::SimulationConfig, "resample_overrides").is_none(),
            "the key is removed from the dwelling table, not the simulation config"
        );
    }

    #[test]
    fn removed_key_rejects_the_dwelling_table_only() {
        // The dwelling-table surface rejects the key before deserialising;
        // a SimulationConfig table never carried it, so that scope stays
        // silent (the scoped rule, not a blanket ban).
        let table: toml::Table =
            toml::from_str("resample_overrides = { dry_bulb = \"zoh\" }").expect("parse table");
        let err = check_removed_toml_keys(&table, KeyScope::DwellingTable, "the dwelling table")
            .expect_err("the removed key is an error");
        let message = err.to_string();
        assert!(
            message.contains("resample_overrides")
                && message.contains("hares.adapters.ochre.hold_weather"),
            "the error names the key and the adapter: {message}"
        );
        let sim_table: toml::Table = toml::from_str("duration = 3600").expect("parse table");
        check_removed_toml_keys(
            &sim_table,
            KeyScope::SimulationConfig,
            "the simulation config",
        )
        .expect("no removed keys in the simulation config scope");
    }

    #[test]
    fn an_out_of_bounds_duration_is_a_deserialization_error_not_a_panic() {
        // Found by the parse_config_toml fuzzer: `Duration::seconds` panics
        // past chrono's millisecond bound, so a huge literal must be rejected
        // through `try_seconds` instead. `i64::MAX` seconds is in bounds for
        // the TOML integer but out of bounds for the duration.
        for seconds in [i64::MAX, 66_666_666_666_666_666, i64::MIN] {
            let text = format!("duration = {seconds}\ntime_res = 2");
            assert!(
                SimulationConfig::from_toml(&text).is_err(),
                "{seconds} seconds must be rejected"
            );
        }
    }

    #[test]
    fn minimal_config_applies_defaults() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse minimal config");
        assert_eq!(cfg.time_res, Duration::seconds(60));
        assert_eq!(cfg.output_chunk_size, 10_000);
        assert_eq!(cfg.setpoint_deadband_c, None);
        assert_eq!(cfg.master_seed, 0);
        assert!(
            cfg.reports.is_empty(),
            "a config with no reports records nothing"
        );
        assert_eq!(
            cfg.max_consecutive_step_failures,
            DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES
        );
        assert_eq!(
            cfg.max_memory_rows, None,
            "the memory report's row cap is off by default: no run's \
             behavior changes until the cap is set"
        );
    }

    /// The memory report's soft cap: a `Memory` destination retains one
    /// row per step in memory (a period frequency's rows are a
    /// reduction of the same stream, never more), so a report over the
    /// cap fails validation naming the report, the projected rows, the
    /// cap and the remediation (stream it to a file, attach a callback,
    /// or raise the cap). The projection is the run's own step count:
    /// known exactly, before the run pays for anything.
    #[test]
    fn a_memory_report_over_the_max_memory_rows_cap_fails_with_the_remediation() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
time_res = 60
max_memory_rows = 50

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#;
        let err = SimulationConfig::from_toml(toml).expect_err("the report is over the cap");
        let message = err.to_string();
        assert!(
            message.contains("frame"),
            "the error names the report: {message}"
        );
        assert!(
            message.contains("60"),
            "the error states the projected rows (the run's 60 steps): {message}"
        );
        assert!(
            message.contains("50"),
            "the error states the cap: {message}"
        );
        assert!(
            message.contains("max_memory_rows"),
            "the error names the knob that raises the cap: {message}"
        );
    }

    #[test]
    fn a_memory_report_under_the_cap_validates() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
time_res = 60
max_memory_rows = 60

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#;
        SimulationConfig::from_toml(toml).expect("the report fits the cap exactly");
    }

    #[test]
    fn the_cap_absent_accepts_any_row_count() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 864000
time_res = 60

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#;
        SimulationConfig::from_toml(toml)
            .expect("no cap set: a year-long memory report validates as always");
    }

    #[test]
    fn the_cap_gates_memory_destinations_only() {
        let dir = std::env::temp_dir().join("hares_max_memory_rows_file_report");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir builds");
        let toml = format!(
            r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
time_res = 60
max_memory_rows = 100

[[reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = {{ parquet = {{ path = "{}" }} }}
"#,
            dir.join("frame.parquet").display()
        );
        SimulationConfig::from_toml(&toml)
            .expect("a file destination streams and retains nothing: the cap does not apply");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn step_failure_budget_is_configurable() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
max_consecutive_step_failures = 0
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse config");
        assert_eq!(cfg.max_consecutive_step_failures, 0);
    }

    #[test]
    fn strict_envelope_lut_defaults_off_and_is_configurable() {
        let head = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n";
        let defaulted = SimulationConfig::from_toml(head).expect("the omitted policy defaults");
        assert!(!defaulted.strict_envelope_lut);

        let strict = SimulationConfig::from_toml(&format!("{head}strict_envelope_lut = true\n"))
            .expect("the strict policy parses");
        assert!(strict.strict_envelope_lut);

        let field = <SimulationConfig as hares_types::DescribeFields>::fields()
            .into_iter()
            .find(|field| field.name == "strict_envelope_lut")
            .expect("the input schema describes the policy");
        assert_eq!(field.value_type, hares_types::ValueType::Boolean);
        assert_eq!(field.default, serde_json::Value::Bool(false));
    }

    #[test]
    fn daylight_saving_defaults_to_hpxml_and_parses_both_modes() {
        let head = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n";
        let defaulted = SimulationConfig::from_toml(head).expect("the omitted mode defaults");
        assert_eq!(defaulted.daylight_saving, DaylightSavingMode::Hpxml);

        let hpxml = SimulationConfig::from_toml(&format!("{head}daylight_saving = \"hpxml\"\n"))
            .expect("the explicit hpxml mode parses");
        assert_eq!(hpxml.daylight_saving, DaylightSavingMode::Hpxml);

        let off = SimulationConfig::from_toml(&format!("{head}daylight_saving = \"off\"\n"))
            .expect("the off mode parses");
        assert_eq!(off.daylight_saving, DaylightSavingMode::Off);

        let round_tripped = SimulationConfig::from_toml(&off.to_toml().expect("serialize"))
            .expect("re-parse serialized config");
        assert_eq!(round_tripped.daylight_saving, DaylightSavingMode::Off);
    }

    #[test]
    fn daylight_saving_rejects_an_unknown_mode() {
        let toml = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n\
                    daylight_saving = \"maybe\"\n";
        let err = SimulationConfig::from_toml(toml).expect_err("an unknown mode is rejected");
        assert!(
            err.to_string().contains("daylight_saving"),
            "the error names the field: {err}"
        );
    }

    #[test]
    fn daylight_saving_off_with_civil_timezone_is_a_contradiction() {
        let toml = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n\
                    civil_timezone = \"America/Denver\"\ndaylight_saving = \"off\"\n";
        let err = SimulationConfig::from_toml(toml)
            .expect_err("an explicit zone and daylight_saving off cannot both hold");
        let message = err.to_string();
        assert!(
            message.contains("civil_timezone") && message.contains("daylight_saving"),
            "the error names both contradicting fields: {message}"
        );
        assert!(
            message.contains("contradict"),
            "the error names the contradiction: {message}"
        );
    }

    #[test]
    fn an_invalid_iana_civil_timezone_is_rejected_at_validation() {
        let toml = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n\
                    civil_timezone = \"Mars/Olympus_Mons\"\n";
        let err = SimulationConfig::from_toml(toml)
            .expect_err("an unknown IANA zone is rejected eagerly, not at runtime");
        assert!(
            err.to_string().contains("Mars/Olympus_Mons"),
            "the error names the rejected zone: {err}"
        );
        SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n\
             civil_timezone = \"America/Denver\"\n",
        )
        .expect("a valid IANA zone validates");
    }

    #[test]
    fn daylight_saving_schema_describes_the_default_and_its_type() {
        let field = <SimulationConfig as hares_types::DescribeFields>::fields()
            .into_iter()
            .find(|field| field.name == "daylight_saving")
            .expect("the input schema describes the daylight-saving mode");
        assert_eq!(field.value_type, hares_types::ValueType::String);
        assert_eq!(field.default, serde_json::json!("hpxml"));
    }

    #[test]
    fn physics_profile_labels_round_trip_and_invalid_tokens_name_both_values() {
        assert_eq!(PhysicsProfile::default(), PhysicsProfile::Accurate);
        assert_eq!(PhysicsProfile::DEFAULT_LABEL, "accurate");
        for (profile, label) in [
            (PhysicsProfile::Accurate, "accurate"),
            (PhysicsProfile::Fast, "fast"),
        ] {
            assert_eq!(profile.as_str(), label);
            assert_eq!(profile.to_string(), label);
            assert_eq!(
                label.parse::<PhysicsProfile>().expect("a label parses"),
                profile
            );
        }
        for invalid in ["turbo", "Accurate", "FAST", ""] {
            let err = invalid
                .parse::<PhysicsProfile>()
                .expect_err("an unknown label is rejected");
            assert!(
                err.contains("\"accurate\"") && err.contains("\"fast\""),
                "the error names both valid tokens: {err}"
            );
        }
    }

    #[test]
    fn physics_profile_defaults_to_accurate_and_always_serializes_explicitly() {
        let head = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n";
        let defaulted = SimulationConfig::from_toml(head).expect("the omitted profile defaults");
        assert_eq!(defaulted.physics_profile, PhysicsProfile::Accurate);

        let toml = defaulted.to_toml().expect("serialize to TOML");
        let table: toml::Table = toml.parse().expect("parse the serialized TOML");
        assert_eq!(
            table.get("physics_profile").and_then(toml::Value::as_str),
            Some("accurate"),
            "TOML serialization always names the profile explicitly"
        );

        let json = serde_json::json!({
            "start_time": "2024-01-01T00:00:00Z",
            "duration": 3600
        });
        let from_json: SimulationConfig =
            serde_json::from_value(json).expect("the omitted profile defaults from JSON");
        assert_eq!(from_json.physics_profile, PhysicsProfile::Accurate);
        let serialized_json =
            serde_json::to_value(&from_json).expect("serialize the config to JSON");
        assert_eq!(
            serialized_json["physics_profile"],
            serde_json::json!("accurate"),
            "JSON serialization always names the profile explicitly"
        );

        for (token, expected) in [
            ("accurate", PhysicsProfile::Accurate),
            ("fast", PhysicsProfile::Fast),
        ] {
            let cfg =
                SimulationConfig::from_toml(&format!("{head}physics_profile = \"{token}\"\n"))
                    .expect("an explicit profile parses from TOML");
            assert_eq!(cfg.physics_profile, expected);
            let round_tripped =
                SimulationConfig::from_toml(&cfg.to_toml().expect("serialize to TOML"))
                    .expect("re-parse the serialized TOML");
            assert_eq!(round_tripped.physics_profile, expected);

            let from_json: SimulationConfig = serde_json::from_value(serde_json::json!({
                "start_time": "2024-01-01T00:00:00Z",
                "duration": 3600,
                "physics_profile": token
            }))
            .expect("an explicit profile parses from JSON");
            assert_eq!(from_json.physics_profile, expected);
            let round_tripped: SimulationConfig = serde_json::from_value(
                serde_json::to_value(&from_json).expect("serialize to JSON"),
            )
            .expect("re-parse the serialized JSON");
            assert_eq!(round_tripped.physics_profile, expected);
        }
    }

    #[test]
    fn physics_profile_rejects_unknown_tokens_in_toml_and_json() {
        let toml = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n\
                    physics_profile = \"turbo\"\n";
        let err = SimulationConfig::from_toml(toml).expect_err("an unknown profile is rejected");
        let message = err.to_string();
        assert!(
            message.contains("accurate") && message.contains("fast"),
            "the TOML error names both valid tokens: {message}"
        );

        let json = serde_json::json!({
            "start_time": "2024-01-01T00:00:00Z",
            "duration": 3600,
            "physics_profile": "turbo"
        });
        let err = serde_json::from_value::<SimulationConfig>(json)
            .expect_err("an unknown profile is rejected from JSON");
        let message = err.to_string();
        assert!(
            message.contains("accurate") && message.contains("fast"),
            "the JSON error names both valid tokens: {message}"
        );
    }

    #[test]
    fn physics_profile_schema_documents_default_values_and_scope() {
        let field = <SimulationConfig as hares_types::DescribeFields>::fields()
            .into_iter()
            .find(|field| field.name == "physics_profile")
            .expect("the input schema describes the physics profile");
        assert_eq!(field.value_type, hares_types::ValueType::String);
        assert_eq!(field.default, serde_json::json!("accurate"));
        let description = field
            .description
            .as_deref()
            .expect("the profile field carries a description");
        let description_lower = description.to_lowercase();
        for needle in [
            "accurate",
            "fast",
            "tarp",
            "starmesh",
            "iso 15099",
            "provisional",
            "linear injection",
            "no per-step projection",
            "parity",
            "measured validation envelope",
            "pre-registered ceilings",
            "docs/validation.md",
        ] {
            assert!(
                description_lower.contains(needle),
                "the physics_profile description names {needle:?}: {description}"
            );
        }
    }

    #[test]
    fn full_config_parses() {
        let toml = r#"
start_time = "2024-06-15T12:00:00Z"
duration = 7200
time_res = 300
output_chunk_size = 5000
setpoint_deadband_c = 1.5
master_seed = 42

[[reports]]
name = "frame"
selection = { verbosity = 5 }
destination = "memory"

[[reports]]
name = "archive"
selection = { named = ["Total Electric Power (kW)"] }
destination = { parquet = { path = "/tmp/sim_output.parquet", overwrite = true } }
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse full config");
        assert_eq!(cfg.time_res, Duration::seconds(300));
        assert_eq!(cfg.output_chunk_size, 5000);
        assert_eq!(cfg.setpoint_deadband_c, Some(1.5));
        assert_eq!(cfg.master_seed, 42);
        assert_eq!(cfg.reports.len(), 2);
        assert_eq!(cfg.reports[0].name, "frame");
        assert_eq!(
            cfg.reports[0].selection,
            Selection::Verbosity(5),
            "the verbosity selection parses"
        );
        assert_eq!(cfg.reports[0].destination, Destination::Memory);
        assert_eq!(
            cfg.reports[1].destination,
            Destination::Parquet {
                path: PathBuf::from("/tmp/sim_output.parquet"),
                overwrite: true,
            },
            "the parquet destination parses with its overwrite flag"
        );
    }

    #[test]
    fn zero_time_res_rejected() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
time_res = 0
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("time_res")),
            "expected time_res validation error, got: {err}"
        );
    }

    #[test]
    fn verbosity_report_above_8_rejected() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600

[[reports]]
name = "frame"
selection = { verbosity = 9 }
destination = "memory"
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("verbosity")),
            "expected verbosity validation error, got: {err}"
        );
    }

    #[test]
    fn duplicate_report_name_is_a_validate_error() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"

[[reports]]
name = "frame"
selection = { verbosity = 3 }
destination = "memory"
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("'frame'")),
            "expected duplicate-name validation error naming the report, got: {err}"
        );
    }

    #[test]
    fn duplicate_report_path_is_a_validate_error() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = { parquet = { path = "/tmp/sim_output.parquet" } }

[[reports]]
name = "copy"
selection = { verbosity = 2 }
destination = { csv = { path = "/tmp/sim_output.parquet" } }
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("/tmp/sim_output.parquet")),
            "expected duplicate-path validation error naming the path, got: {err}"
        );
    }

    #[test]
    fn misaligned_duration_rejected() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3601
time_res = 60
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("divisible")),
            "expected alignment validation error, got: {err}"
        );
    }

    #[test]
    fn timestep_count_correct() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 86400
time_res = 300
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse config");
        assert_eq!(cfg.timestep_count(), 288); // 86400 / 300
    }

    #[test]
    fn zero_duration_rejected() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 0
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("duration")),
            "expected duration validation error, got: {err}"
        );
    }

    #[test]
    fn invalid_toml_returns_parse_error() {
        let err = SimulationConfig::from_toml("not valid { toml").unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn verbosity_report_boundary_values() {
        for v in 0..=8 {
            let toml = format!(
                r#"
start_time = "2024-01-01T00:00:00Z"
duration = 60

[[reports]]
name = "frame"
selection = {{ verbosity = {v} }}
destination = "memory"
"#
            );
            assert!(
                SimulationConfig::from_toml(&toml).is_ok(),
                "verbosity {v} should be valid"
            );
        }
    }

    #[test]
    fn negative_deadband_rejected() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
setpoint_deadband_c = -0.1
"#;
        let err = SimulationConfig::from_toml(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(ref msg) if msg.contains("setpoint_deadband_c")),
            "expected deadband validation error, got: {err}"
        );
    }

    /// A minimal config takes the documented HVAC COP guard defaults.
    #[test]
    fn minimal_config_defaults_the_hvac_cop_guards() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse minimal config");
        assert_eq!(
            cfg.metrics_min_hvac_runtime_fraction,
            DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION
        );
        assert_eq!(cfg.metrics_min_hvac_runtime_fraction, 0.01);
        assert_eq!(
            cfg.metrics_min_hvac_delivered_j,
            DEFAULT_METRICS_MIN_HVAC_DELIVERED_J
        );
        assert_eq!(cfg.metrics_min_hvac_delivered_j, 3_600_000.0);
    }

    /// Explicit guard thresholds survive a TOML round trip.
    #[test]
    fn hvac_cop_guard_thresholds_round_trip_through_toml() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
metrics_min_hvac_runtime_fraction = 0.25
metrics_min_hvac_delivered_j = 7_200_000.0
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse explicit guards");
        assert_eq!(cfg.metrics_min_hvac_runtime_fraction, 0.25);
        assert_eq!(cfg.metrics_min_hvac_delivered_j, 7_200_000.0);
        let serialized = cfg.to_toml().expect("serialize the config");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse the serialized config");
        assert_eq!(cfg, round_tripped);
    }

    /// The inclusive guard boundaries validate.
    #[test]
    fn hvac_cop_guard_boundary_values_validate() {
        for runtime_fraction in [0.0, 0.01, 1.0] {
            let cfg = config_with_guards(runtime_fraction, DEFAULT_METRICS_MIN_HVAC_DELIVERED_J);
            cfg.validate().unwrap_or_else(|err| {
                panic!("runtime fraction {runtime_fraction} must validate: {err}")
            });
        }
        for delivered_j in [0.0, DEFAULT_METRICS_MIN_HVAC_DELIVERED_J] {
            let cfg = config_with_guards(DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION, delivered_j);
            cfg.validate()
                .unwrap_or_else(|err| panic!("delivered {delivered_j} J must validate: {err}"));
        }
    }

    /// Out-of-range or non-finite guard thresholds fail closed naming the field
    /// and the bound.
    #[test]
    fn invalid_hvac_cop_guards_fail_closed() {
        for runtime_fraction in [-0.01, 1.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let cfg = config_with_guards(runtime_fraction, DEFAULT_METRICS_MIN_HVAC_DELIVERED_J);
            let err = cfg
                .validate()
                .expect_err("an out-of-range runtime fraction must fail");
            assert!(
                matches!(err, ConfigError::Validation(ref msg)
                    if msg.contains("metrics_min_hvac_runtime_fraction")
                        && msg.contains("[0.0, 1.0]")),
                "runtime fraction {runtime_fraction} must name the field and bound: {err}"
            );
        }
        for delivered_j in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let cfg = config_with_guards(DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION, delivered_j);
            let err = cfg
                .validate()
                .expect_err("an out-of-range delivered energy must fail");
            assert!(
                matches!(err, ConfigError::Validation(ref msg)
                    if msg.contains("metrics_min_hvac_delivered_j")
                        && msg.contains(">= 0.0")),
                "delivered {delivered_j} J must name the field and bound: {err}"
            );
        }
    }

    /// Non-finite guard thresholds in TOML fail validation with the same
    /// field-specific errors as a Rust-built config.
    #[test]
    fn non_finite_hvac_cop_guards_in_toml_fail_closed() {
        for (field, bound) in [
            ("metrics_min_hvac_runtime_fraction", "[0.0, 1.0]"),
            ("metrics_min_hvac_delivered_j", ">= 0.0"),
        ] {
            for value in ["nan", "inf", "-inf"] {
                let toml = format!(
                    "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n{field} = {value}\n"
                );
                let err = SimulationConfig::from_toml(&toml)
                    .expect_err("a non-finite TOML guard must fail validation");
                assert!(
                    matches!(err, ConfigError::Validation(ref msg)
                        if msg.contains(field) && msg.contains(bound)),
                    "{field} = {value} must name the field and bound: {err}"
                );
            }
        }
    }

    /// A minimal valid config with the guard thresholds overridden, for
    /// exercising `validate` directly on a Rust-built config.
    fn config_with_guards(
        metrics_min_hvac_runtime_fraction: f64,
        metrics_min_hvac_delivered_j: f64,
    ) -> SimulationConfig {
        let mut cfg = SimulationConfig::from_toml(
            r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600
"#,
        )
        .expect("parse minimal config");
        cfg.metrics_min_hvac_runtime_fraction = metrics_min_hvac_runtime_fraction;
        cfg.metrics_min_hvac_delivered_j = metrics_min_hvac_delivered_j;
        cfg
    }

    #[test]
    fn simulation_config_implements_serialize() {
        fn _assert_serialize<T: serde::Serialize>() {}
        _assert_serialize::<SimulationConfig>();
    }

    #[test]
    fn round_trip_minimal_config() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse minimal config");
        let serialized = toml::to_string(&cfg).expect("serialize");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse serialized config");
        assert_eq!(
            cfg, round_tripped,
            "minimal config differs after TOML round-trip"
        );
    }

    #[test]
    fn round_trip_full_config() {
        let toml = r#"
start_time = "2024-06-15T12:00:00+00:00"
duration = 7200
time_res = 300
output_chunk_size = 5000
setpoint_deadband_c = 1.5
master_seed = 42
civil_timezone = "America/Denver"

[[reports]]
name = "frame"
selection = { verbosity = 5 }
destination = "memory"

[[reports]]
name = "archive"
selection = { pattern = "Total *" }
destination = { parquet = { path = "/tmp/sim_output.parquet", overwrite = true } }

[site_location]
latitude_deg = 39.7392
longitude_deg = -104.9903
elevation_m = 1609.0
utc_offset_h = -7.0
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse full config");
        let serialized = toml::to_string(&cfg).expect("serialize");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse serialized config");
        assert_eq!(
            cfg, round_tripped,
            "full config differs after TOML round-trip"
        );
    }

    #[test]
    fn grid_service_defaults_to_the_60hz_service() {
        let cfg = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("parse minimal config");
        assert_eq!(cfg.grid, GridServiceConfig::default());
        assert_eq!(cfg.grid.frequency_hz, 60.0);
        assert_eq!(cfg.grid.voltage_pu, 1.0);
    }

    #[test]
    fn grid_service_toml_round_trip() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[grid]
frequency_hz = 50.0
voltage_pu = 0.96
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse config with a grid service");
        assert_eq!(
            cfg.grid,
            GridServiceConfig {
                frequency_hz: 50.0,
                voltage_pu: 0.96,
                service: None,
                site_export_limit_w: None,
            }
        );
        let serialized = cfg.to_toml().expect("serialize the config");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse the serialized config");
        assert_eq!(round_tripped.grid, cfg.grid);
    }

    #[test]
    fn grid_service_partial_toml_uses_field_defaults() {
        let frequency_only = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600\n\
             [grid]\nfrequency_hz = 50.0",
        )
        .expect("a partial grid table defaults its voltage");
        assert_eq!(frequency_only.grid.frequency_hz, 50.0);
        assert_eq!(frequency_only.grid.voltage_pu, 1.0);

        let voltage_only = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600\n\
             [grid]\nvoltage_pu = 0.96",
        )
        .expect("a partial grid table defaults its frequency");
        assert_eq!(voltage_only.grid.frequency_hz, 60.0);
        assert_eq!(voltage_only.grid.voltage_pu, 0.96);
    }

    #[test]
    fn grid_service_rejects_unknown_fields() {
        let err = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600\n\
             [grid]\nfrequency_hz = 50.0\nfrequency = 50.0",
        )
        .expect_err("an unknown grid field must not be silently ignored");
        assert!(
            err.to_string().contains("frequency"),
            "the error names the unknown field: {err}"
        );
    }

    #[test]
    fn grid_service_accepts_standard_frequencies_and_voltage_band_edges() {
        let base = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("base config");
        for frequency_hz in [50.0, 60.0] {
            for voltage_pu in [0.5, 1.0, 1.5] {
                let mut cfg = base.clone();
                cfg.grid = GridServiceConfig {
                    frequency_hz,
                    voltage_pu,
                    service: None,
                    site_export_limit_w: None,
                };
                cfg.validate().unwrap_or_else(|err| {
                    panic!("{frequency_hz} Hz at {voltage_pu} pu is in contract: {err}")
                });
            }
        }
    }

    #[test]
    fn grid_service_rejects_off_nominal_frequency() {
        let base = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("base config");
        for invalid in [58.0, 0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut cfg = base.clone();
            cfg.grid.frequency_hz = invalid;
            let err = cfg
                .validate()
                .expect_err("a non-standard nominal frequency must fail validation");
            let message = err.to_string();
            assert!(
                message.contains("frequency_hz"),
                "the error names the invalid parameter ({invalid}): {message}"
            );
            assert!(
                message.contains("set_frequency()"),
                "the error directs off-nominal disturbance tests to set_frequency ({invalid}): {message}"
            );
        }
    }

    #[test]
    fn grid_service_rejects_off_nominal_frequency_from_toml() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[grid]
frequency_hz = 58.0
"#;
        let err = SimulationConfig::from_toml(toml)
            .expect_err("a non-standard nominal frequency is rejected on the TOML path too");
        assert!(
            err.to_string().contains("frequency_hz"),
            "the error names the invalid parameter: {err}"
        );
    }

    #[test]
    fn grid_service_rejects_out_of_band_voltage() {
        let base = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("base config");
        for invalid in [0.0, 0.4, 1.6, f64::NAN, f64::INFINITY] {
            let mut cfg = base.clone();
            cfg.grid.voltage_pu = invalid;
            let err = cfg
                .validate()
                .expect_err("an out-of-band baseline voltage must fail validation");
            let message = err.to_string();
            assert!(
                message.contains("voltage_pu"),
                "the error names the invalid parameter ({invalid}): {message}"
            );
            assert!(
                message.contains("[0.5, 1.5]"),
                "the error names the required band ({invalid}): {message}"
            );
        }
    }

    #[test]
    fn grid_service_resolves_an_undeclared_service_to_split_phase() {
        let cfg = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("a config without a service");
        assert_eq!(cfg.grid.service, None);
        assert_eq!(
            cfg.grid.resolved_service(),
            ElectricalService::north_america_split_phase(),
            "an undeclared service resolves to the North American split-phase default"
        );
    }

    #[test]
    fn grid_service_default_serialization_omits_the_service() {
        let cfg = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("minimal config");
        let serialized = cfg.to_toml().expect("serialize");
        assert!(
            !serialized.contains("service"),
            "an undeclared service must not serialize: {serialized}"
        );
    }

    #[test]
    fn grid_service_parses_a_preset_name_and_round_trips() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[grid]
frequency_hz = 50.0
voltage_pu = 0.96
service = "iec_three_phase_400v"
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("a preset service parses");
        assert_eq!(
            cfg.grid.service,
            Some(ElectricalService::iec_three_phase_400v())
        );
        assert_eq!(
            cfg.grid.resolved_service(),
            ElectricalService::iec_three_phase_400v()
        );
        let serialized = cfg.to_toml().expect("serialize");
        assert!(
            serialized.contains("service = \"iec_three_phase_400v\""),
            "a preset service serializes back to its name: {serialized}"
        );
        let round_tripped = SimulationConfig::from_toml(&serialized).expect("re-parse");
        assert_eq!(round_tripped.grid, cfg.grid);
    }

    #[test]
    fn grid_service_parses_an_explicit_table_and_round_trips() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[grid]
frequency_hz = 50.0
service = { phase = "three_phase_wye", line_to_neutral_v = 240.0, line_to_line_v = 415.0, standard = "iec", busbar_rule = "iec_load_side_summation", main_breaker_a = 63, busbar_rating_a = 100 }
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("an explicit service parses");
        let service = cfg.grid.service.expect("the table sets a service");
        assert_eq!(service.phase, ServicePhase::ThreePhaseWye);
        assert_eq!(service.line_to_neutral_v, 240.0);
        assert_eq!(service.line_to_line_v, Some(415.0));
        assert_eq!(service.standard, ElectricalStandard::Iec);
        assert_eq!(service.busbar_rule, BusbarRule::IecLoadSideSummation);
        assert_eq!(service.main_breaker_a, Some(63));
        assert_eq!(service.busbar_rating_a, Some(100));
        let serialized = cfg.to_toml().expect("serialize");
        let round_tripped = SimulationConfig::from_toml(&serialized).expect("re-parse");
        assert_eq!(round_tripped.grid, cfg.grid);
    }

    #[test]
    fn grid_service_rejects_an_unknown_preset_name() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[grid]
service = "european_230v"
"#;
        let err = SimulationConfig::from_toml(toml).expect_err("an unknown preset fails closed");
        let message = err.to_string();
        assert!(
            message.contains("european_230v"),
            "the error names the rejected value: {message}"
        );
    }

    #[test]
    fn grid_service_rejects_an_unknown_explicit_table_key() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[grid]
service = { line_to_neutral_v = 230.0, standard = "iec", phase_count = 3 }
"#;
        let err =
            SimulationConfig::from_toml(toml).expect_err("an unknown service key fails closed");
        assert!(
            err.to_string().contains("phase_count"),
            "the error names the unknown key: {err}"
        );
    }

    #[test]
    fn grid_service_validation_fails_closed_on_an_invalid_service() {
        let base = SimulationConfig::from_toml(
            "start_time = \"2024-01-01T00:00:00+00:00\"\nduration = 3600",
        )
        .expect("base config");
        let mut cfg = base.clone();
        cfg.grid.service = Some(ElectricalService {
            line_to_line_v: Some(230.0),
            ..ElectricalService::north_america_split_phase()
        });
        let err = cfg
            .validate()
            .expect_err("a split-phase line-to-line outside 1% must fail");
        assert!(
            err.to_string().contains("line_to_line_v"),
            "the error names the violated field: {err}"
        );
    }

    #[test]
    fn grid_service_schema_describes_a_sample_service() {
        let grid = <SimulationConfig as hares_types::DescribeFields>::fields()
            .into_iter()
            .find(|field| field.name == "grid")
            .expect("the input schema describes the grid service");
        assert_eq!(grid.value_type, hares_types::ValueType::Object);
        assert_eq!(
            grid.default["service"],
            serde_json::json!("north_america_split_phase"),
            "the schema's grid sample carries a sample electrical service"
        );
        assert_eq!(grid.default["frequency_hz"], serde_json::json!(60.0));
        assert_eq!(grid.default["voltage_pu"], serde_json::json!(1.0));
    }

    #[test]
    fn simulation_config_rejects_unknown_key() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600
output_verboisty = 3
"#;
        let err = SimulationConfig::from_toml(toml)
            .expect_err("an unknown key is a typed error, not a silently ignored one");
        assert!(
            err.to_string().contains("output_verboisty"),
            "the error must name the key, got: {err}"
        );
    }

    #[test]
    fn health_policy_defaults_to_empty() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse minimal config");
        assert_eq!(
            cfg.health_policy,
            HealthPolicy::default(),
            "a config without a health policy carries the empty one"
        );
        let serialized = cfg.to_toml().expect("serialize");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse serialized config");
        assert_eq!(
            round_tripped.health_policy,
            HealthPolicy::default(),
            "the empty policy round-trips as the empty one"
        );
    }

    #[test]
    fn health_policy_toml_round_trip() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[health_policy]
max_port_rollbacks = 2
max_clamped_actions = 4
require_warmup_convergence = true
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse config with a policy");
        assert_eq!(cfg.health_policy.max_port_rollbacks, Some(2));
        assert_eq!(cfg.health_policy.max_rejected_control_signals, None);
        assert_eq!(cfg.health_policy.max_clamped_actions, Some(4));
        assert_eq!(cfg.health_policy.max_curve_index_clamps, None);
        assert!(cfg.health_policy.require_warmup_convergence);
        let serialized = cfg.to_toml().expect("serialize config");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse serialized config");
        assert_eq!(cfg, round_tripped, "the policy round-trips through TOML");
    }

    #[test]
    fn health_policy_partial_table_is_legal() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[health_policy]
max_port_rollbacks = 0
"#;
        let cfg = SimulationConfig::from_toml(toml)
            .expect("a partial policy table parses, the other fields defaulting");
        assert_eq!(cfg.health_policy.max_port_rollbacks, Some(0));
        assert_eq!(cfg.health_policy.max_rejected_control_signals, None);
        assert_eq!(cfg.health_policy.max_clamped_actions, None);
        assert_eq!(cfg.health_policy.max_curve_index_clamps, None);
        assert!(!cfg.health_policy.require_warmup_convergence);
    }

    #[test]
    fn health_policy_unknown_key_is_an_error() {
        let toml = r#"
start_time = "2024-01-01T00:00:00+00:00"
duration = 3600

[health_policy]
max_evictions = 0
"#;
        let err = SimulationConfig::from_toml(toml)
            .expect_err("an unknown policy key is a typed error, not a silently ignored one");
        assert!(
            err.to_string().contains("max_evictions"),
            "the error must name the key, got: {err}"
        );
    }

    #[test]
    fn health_policy_strict_sets_every_limit_to_zero_and_requires_convergence() {
        let policy = HealthPolicy::strict();
        assert_eq!(policy.max_port_rollbacks, Some(0));
        assert_eq!(policy.max_rejected_control_signals, Some(0));
        assert_eq!(policy.max_clamped_actions, Some(0));
        assert_eq!(policy.max_curve_index_clamps, Some(0));
        assert!(policy.require_warmup_convergence);
        // The strict policy's limits read off the events they gate.
        assert_eq!(
            policy.limit_for(hares_types::HealthEvent::PortRollback),
            Some(0)
        );
        assert_eq!(
            policy.limit_for(hares_types::HealthEvent::WarmupNotConverged),
            None,
            "the warm-up requirement is its own field, not a counter limit"
        );
        assert_eq!(
            HealthPolicy::default().limit_for(hares_types::HealthEvent::ClampedAction),
            None,
            "the empty policy sets no limit: nothing escalates"
        );
    }

    #[test]
    fn time_res_beyond_u32_seconds_is_an_error() {
        let cfg = SimulationConfig {
            metrics_min_hvac_runtime_fraction: DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: DateTime::<FixedOffset>::parse_from_rfc3339("2024-01-01T00:00:00Z")
                .expect("start time parses"),
            duration: Duration::seconds(i64::from(u32::MAX) * 2),
            time_res: Duration::seconds(i64::from(u32::MAX) + 1),
            reports: Vec::new(),
            diagnostics: false,
            metrics: false,
            output_chunk_size: 10_000,
            setpoint_deadband_c: None,
            master_seed: 0,
            civil_timezone: None,
            site_location: SiteLocationOverride::default(),
            max_consecutive_step_failures: DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: crate::HealthPolicy::default(),
            first_hour_interpolation: FirstHour::default(),
            weather_year: WeatherYear::default(),
            warmup: crate::Warmup::default(),
            strict_envelope_lut: false,
            physics_profile: PhysicsProfile::default(),
        };
        let err = cfg
            .time_res_secs_u32()
            .expect_err("a resolution beyond u32 seconds is an error, not a 3600 s fallback");
        assert!(
            err.to_string().contains("time_res"),
            "the error must name the resolution, got: {err}"
        );
    }

    // Row 38: the report checks run on every construction path, so the
    // TOML path and a Rust-built config fail the same duplicate with the
    // message the Python constructor raises.
    #[test]
    fn built_config_validates_like_the_toml_path() {
        let report = |name: &str, path: Option<&str>| ReportSpec {
            name: name.to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::default(),
            destination: path.map_or(Destination::Memory, |p| Destination::Csv {
                path: PathBuf::from(p),
                overwrite: false,
            }),
        };
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = { csv = { path = "/tmp/sim_output.csv" } }

[[reports]]
name = "copy"
selection = { verbosity = 2 }
destination = { csv = { path = "/tmp/sim_output.csv" } }
"#;
        let toml_err = SimulationConfig::from_toml(toml)
            .expect_err("a duplicate report path is a validate error on the TOML path too");
        let built = SimulationConfig {
            metrics_min_hvac_runtime_fraction: DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: DateTime::<FixedOffset>::parse_from_rfc3339("2024-01-01T00:00:00Z")
                .expect("start time parses"),
            duration: Duration::seconds(3600),
            time_res: Duration::seconds(60),
            reports: vec![
                report("frame", Some("/tmp/sim_output.csv")),
                report("copy", Some("/tmp/sim_output.csv")),
            ],
            diagnostics: false,
            metrics: false,
            output_chunk_size: 10_000,
            setpoint_deadband_c: None,
            master_seed: 0,
            civil_timezone: None,
            site_location: SiteLocationOverride::default(),
            max_consecutive_step_failures: DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: crate::HealthPolicy::default(),
            first_hour_interpolation: FirstHour::default(),
            weather_year: WeatherYear::default(),
            warmup: crate::Warmup::default(),
            strict_envelope_lut: false,
            physics_profile: PhysicsProfile::default(),
        };
        let built_err = built
            .validate()
            .expect_err("the same config built in Rust fails validate()");
        assert_eq!(
            built_err.to_string(),
            toml_err.to_string(),
            "one report check, one message, on every path"
        );
    }

    // Row 34: the site-location check runs on every construction path, so
    // the TOML path and a Rust-built config fail the same out-of-range
    // coordinate with the message the Python constructor raises.
    #[test]
    fn toml_site_location_out_of_range_is_a_validate_error() {
        let toml = r#"
start_time = "2024-01-01T00:00:00Z"
duration = 3600

[site_location]
latitude_deg = 95.0
"#;
        let toml_err = SimulationConfig::from_toml(toml)
            .expect_err("an out-of-range site coordinate is a validate error on the TOML path too");
        let built = SimulationConfig {
            metrics_min_hvac_runtime_fraction: DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: DateTime::<FixedOffset>::parse_from_rfc3339("2024-01-01T00:00:00Z")
                .expect("start time parses"),
            duration: Duration::seconds(3600),
            time_res: Duration::seconds(60),
            reports: Vec::new(),
            diagnostics: false,
            metrics: false,
            output_chunk_size: 10_000,
            setpoint_deadband_c: None,
            master_seed: 0,
            civil_timezone: None,
            site_location: SiteLocationOverride {
                latitude_deg: Some(95.0),
                ..SiteLocationOverride::default()
            },
            max_consecutive_step_failures: DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: crate::HealthPolicy::default(),
            first_hour_interpolation: FirstHour::default(),
            weather_year: WeatherYear::default(),
            warmup: crate::Warmup::default(),
            strict_envelope_lut: false,
            physics_profile: PhysicsProfile::default(),
        };
        let built_err = built
            .validate()
            .expect_err("the same config built in Rust fails validate()");
        assert_eq!(
            built_err.to_string(),
            toml_err.to_string(),
            "one site-location check, one message, on every path"
        );
        assert!(
            built_err.to_string().contains("latitude")
                && built_err.to_string().contains("[-90, 90]"),
            "the message names the field and its range, got: {built_err}"
        );
    }

    #[test]
    fn site_location_validation_covers_every_field_and_boundary() {
        let valid = [
            (Some(90.0), Some(180.0), Some(9000.0), Some(14.0)),
            (Some(-90.0), Some(-180.0), Some(-500.0), Some(-14.0)),
            (None, None, None, None),
        ];
        for (lat, lon, elev, off) in valid {
            let site = SiteLocationOverride {
                latitude_deg: lat,
                longitude_deg: lon,
                elevation_m: elev,
                utc_offset_h: off,
            };
            site.validate()
                .expect("boundary values are inside the physical ranges");
        }
        let rejected: [(&str, SiteLocationOverride); 12] = [
            (
                "latitude",
                SiteLocationOverride {
                    latitude_deg: Some(90.001),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "latitude",
                SiteLocationOverride {
                    latitude_deg: Some(f64::NAN),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "longitude",
                SiteLocationOverride {
                    longitude_deg: Some(-180.001),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "longitude",
                SiteLocationOverride {
                    longitude_deg: Some(f64::INFINITY),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "elevation_m",
                SiteLocationOverride {
                    elevation_m: Some(9000.1),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "elevation_m",
                SiteLocationOverride {
                    elevation_m: Some(-500.1),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "elevation_m",
                SiteLocationOverride {
                    elevation_m: Some(f64::NAN),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "elevation_m",
                SiteLocationOverride {
                    elevation_m: Some(f64::INFINITY),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "elevation_m",
                SiteLocationOverride {
                    elevation_m: Some(f64::NEG_INFINITY),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "utc_offset_h",
                SiteLocationOverride {
                    utc_offset_h: Some(14.1),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "utc_offset_h",
                SiteLocationOverride {
                    utc_offset_h: Some(f64::NEG_INFINITY),
                    ..SiteLocationOverride::default()
                },
            ),
            (
                "latitude",
                SiteLocationOverride {
                    latitude_deg: Some(f64::NAN),
                    longitude_deg: Some(f64::NAN),
                    elevation_m: Some(f64::NAN),
                    utc_offset_h: Some(f64::NAN),
                },
            ),
        ];
        for (field, site) in rejected {
            let err = site
                .validate()
                .expect_err("an out-of-range field is an error");
            assert!(
                err.to_string().contains(field),
                "the message names the offending field {field}, got: {err}"
            );
        }
    }

    #[test]
    fn removed_key_messages_are_shared_by_every_surface() {
        // The message the synthetic [simulation] table's check raises and the
        // message a Python keyword surface raises are one string: the
        // replacement text the row carries.
        let duration_s = removed_key_message(KeyScope::SimulationConfig, "duration_s")
            .expect("duration_s is a removed key of the simulation config");
        assert!(
            duration_s.contains("duration (seconds)"),
            "the message names the replacement, got: {duration_s}"
        );
        let latitude = removed_key_message(KeyScope::PythonKeyword, "latitude")
            .expect("latitude is a removed keyword");
        assert!(
            latitude.contains("site_location") && latitude.contains("latitude_deg"),
            "the message names the replacement, got: {latitude}"
        );
        assert!(
            removed_key_message(KeyScope::SimulationConfig, "not_removed").is_none(),
            "an unknown key is no removed key"
        );
    }

    #[test]
    fn removed_keys_scopes_pin_this_rows_rows() {
        // Every row this entry adds, in its scope: the dwelling table's
        // [output] table, the [simulation] table's old keys (the output
        // booleans among them, removed by the destinations row), and the
        // Python keyword surface's old names.
        let expected: [(KeyScope, &str); 18] = [
            (KeyScope::DwellingTable, "output"),
            (KeyScope::DwellingTable, "initialization_duration"),
            (KeyScope::DwellingTable, "initialization_duration_s"),
            (KeyScope::SimulationConfig, "initialization_duration_s"),
            (KeyScope::SimulationConfig, "duration_s"),
            (KeyScope::SimulationConfig, "time_res_s"),
            (KeyScope::SimulationConfig, "write_output"),
            (KeyScope::SimulationConfig, "output_format"),
            (KeyScope::SimulationConfig, "output_path"),
            (KeyScope::SimulationConfig, "output_verbosity"),
            (KeyScope::SimulationConfig, "retain_batches"),
            (KeyScope::SimulationConfig, "rotation"),
            (KeyScope::PythonKeyword, "latitude"),
            (KeyScope::PythonKeyword, "longitude"),
            (KeyScope::PythonKeyword, "elevation_m"),
            (KeyScope::PythonKeyword, "utc_offset_h"),
            (KeyScope::PythonKeyword, "output_to_parquet"),
            (KeyScope::PythonKeyword, "defaults_path"),
        ];
        for (scope, key) in expected {
            assert!(
                removed_key(scope, key).is_some(),
                "{key:?} must be a removed key of the {scope:?} scope"
            );
        }
        // The warm-up keys are removed from the dwelling table's scope and
        // name the simulation config's warmup field.
        for key in ["initialization_duration", "initialization_duration_s"] {
            let replacement = removed_key(KeyScope::DwellingTable, key)
                .unwrap_or_else(|| panic!("{key} must be a removed key of the dwelling table"));
            assert!(
                replacement.contains("SimulationConfig.warmup"),
                "the {key} row must name SimulationConfig.warmup: {replacement}"
            );
        }
        // The output booleans' rows name the report list: every surface's
        // error points at SimulationConfig.reports.
        for key in [
            "write_output",
            "output_format",
            "output_path",
            "output_verbosity",
            "retain_batches",
            "rotation",
            "output_to_parquet",
        ] {
            let scope = if key == "output_to_parquet" {
                KeyScope::PythonKeyword
            } else {
                KeyScope::SimulationConfig
            };
            let replacement =
                removed_key(scope, key).unwrap_or_else(|| panic!("{key} must be a removed key"));
            assert!(
                replacement.contains("reports"),
                "the {key} row must name the report list, got: {replacement}"
            );
        }
    }

    #[test]
    fn to_toml_inverts_from_toml() {
        let toml = r#"
start_time = "2024-06-15T12:00:00+00:00"
duration = 7200
time_res = 300
output_chunk_size = 5000
setpoint_deadband_c = 1.5
master_seed = 42
civil_timezone = "America/Denver"
max_consecutive_step_failures = 2

[[reports]]
name = "frame"
selection = { verbosity = 5 }
destination = "memory"

[[reports]]
name = "archive"
selection = { pattern = "Total *" }
destination = { parquet = { path = "/tmp/sim_output.parquet", overwrite = true } }

[site_location]
latitude_deg = 39.7392
longitude_deg = -104.9903
elevation_m = 1609.0
utc_offset_h = -7.0
"#;
        let cfg = SimulationConfig::from_toml(toml).expect("parse config");
        let serialized = cfg.to_toml().expect("serialize config");
        let round_tripped =
            SimulationConfig::from_toml(&serialized).expect("re-parse serialized config");
        assert_eq!(cfg, round_tripped, "to_toml inverts from_toml");
        for key in [
            "start_time",
            "duration",
            "time_res",
            "output_chunk_size",
            "setpoint_deadband_c",
            "master_seed",
            "civil_timezone",
            "daylight_saving",
            "max_consecutive_step_failures",
            "site_location",
            "reports",
        ] {
            assert!(
                serialized.contains(key),
                "the serialized TOML carries the field name {key}: {serialized}"
            );
        }
    }

    #[test]
    fn from_toml_rejects_the_removed_simulation_keys() {
        for (key, value) in [
            ("duration_s", "3600"),
            ("time_res_s", "60"),
            ("initialization_duration_s", "86400"),
        ] {
            let toml = format!(
                "\nstart_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n{key} = {value}\n"
            );
            let err = SimulationConfig::from_toml(&toml)
                .expect_err("a removed [simulation] key is an error on the plain TOML path too");
            assert!(
                err.to_string().contains(key),
                "the error names the removed key {key}, got: {err}"
            );
        }
        // The output booleans' rows name the report list: the file path,
        // the format, the retention and the verbosity all move into the
        // reports.
        for (key, value) in [
            ("write_output", "false"),
            ("output_format", "\"parquet\""),
            ("output_path", "\"out.csv\""),
            ("output_verbosity", "2"),
            ("retain_batches", "true"),
            ("rotation", "\"daily\""),
        ] {
            let toml = format!(
                "\nstart_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n{key} = {value}\n"
            );
            let err = SimulationConfig::from_toml(&toml)
                .expect_err("a removed output key is an error on the plain TOML path too");
            assert!(
                err.to_string().contains(key) && err.to_string().contains("reports"),
                "the error names the removed key {key} and the report list, got: {err}"
            );
        }
    }

    /// A minimal config with no warmup key carries the default converging
    /// warm-up: EnergyPlus's defaults (0.4 delta C, 0.04, at least 1 and at
    /// most 25 warm-up days).
    #[test]
    fn minimal_config_warms_up_by_default() {
        let cfg =
            SimulationConfig::from_toml("start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n")
                .expect("parse minimal config");
        assert_eq!(
            cfg.warmup,
            Warmup::Converge(WarmupConfig {
                temperature_tolerance_c: 0.4,
                loads_tolerance: 0.04,
                min_days: 1,
                max_days: 25,
            }),
            "an omitted warmup key means the default converging warm-up"
        );
    }

    /// The three warmup TOML forms round trip: the string "disabled", the
    /// omitted key, and a full [warmup] table, each parse to the expected
    /// `Warmup` and serialise back to the same TOML.
    #[test]
    fn warmup_toml_forms_round_trip() {
        let head = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n";

        let disabled = SimulationConfig::from_toml(&format!("{head}warmup = \"disabled\"\n"))
            .expect("parse the string form");
        assert_eq!(disabled.warmup, Warmup::Disabled);
        let text = disabled.to_toml().expect("serialise");
        let table: toml::Table = toml::from_str(&text).expect("parse back");
        assert_eq!(
            table.get("warmup").and_then(|v| v.as_str()),
            Some("disabled"),
            "the string form serialises as the same string: {text}"
        );

        let defaulted = SimulationConfig::from_toml(head).expect("parse the omitted key");
        let text = defaulted.to_toml().expect("serialise");
        let again = SimulationConfig::from_toml(&text).expect("parse back");
        assert_eq!(again.warmup, defaulted.warmup, "the default round trips");
        assert_eq!(
            again.warmup,
            Warmup::Converge(WarmupConfig::default()),
            "the omitted key parses to the Rust default"
        );

        let full = SimulationConfig::from_toml(&format!(
            "{head}[warmup]\ntemperature_tolerance_c = 0.3\nloads_tolerance = 0.05\nmin_days = 2\nmax_days = 20\n"
        ))
        .expect("parse the table form");
        assert_eq!(
            full.warmup,
            Warmup::Converge(WarmupConfig {
                temperature_tolerance_c: 0.3,
                loads_tolerance: 0.05,
                min_days: 2,
                max_days: 20,
            })
        );
        let text = full.to_toml().expect("serialise");
        let again = SimulationConfig::from_toml(&text).expect("parse back");
        assert_eq!(again.warmup, full.warmup, "the table form round trips");
    }

    /// A partial [warmup] table is legal: every unset field keeps its
    /// EnergyPlus default, and an unknown field is named by the error.
    #[test]
    fn warmup_partial_table_and_unknown_field() {
        let head = "start_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n";
        let partial = SimulationConfig::from_toml(&format!("{head}[warmup]\nmax_days = 3\n"))
            .expect("a partial [warmup] table is legal");
        assert_eq!(
            partial.warmup,
            Warmup::Converge(WarmupConfig {
                max_days: 3,
                ..WarmupConfig::default()
            })
        );
        let toml = format!("{head}[warmup]\nno_such_field = 1\n");
        let err = SimulationConfig::from_toml(&toml).expect_err("an unknown field is an error");
        assert!(
            err.to_string().contains("no_such_field"),
            "the error names the unknown field: {err}"
        );
        let toml = format!("{head}warmup = \"converge\"\n");
        let err =
            SimulationConfig::from_toml(&toml).expect_err("an unknown string form is an error");
        assert!(
            err.to_string().contains("disabled"),
            "the error names the accepted spelling: {err}"
        );
    }

    /// A minimum above the maximum is a config error: EnergyPlus silently
    /// resets the maximum to the minimum
    /// (`HeatBalanceManager.cc:686-697`); HARES asks for the day counts it
    /// should run instead of substituting.
    #[test]
    fn min_days_above_max_days_is_a_config_error() {
        let toml = "\nstart_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n[warmup]\nmin_days = 3\nmax_days = 2\n";
        let err = SimulationConfig::from_toml(toml).expect_err("min above max is an error");
        let message = err.to_string();
        assert!(
            message.contains("min_days") && message.contains("max_days"),
            "the error names both: {message}"
        );
    }

    /// `validate()` rejects a tolerance outside EnergyPlus's IDD bounds
    /// `(0, 0.5]`, a day count of 0, and a minimum above the maximum.
    #[test]
    fn warmup_validation_bounds() {
        let build = |mutate: fn(&mut WarmupConfig)| {
            let mut config = WarmupConfig::default();
            mutate(&mut config);
            let cfg = config_for_warmup(config);
            cfg.validate().err().map(|err| err.to_string())
        };
        fn config_for_warmup(warmup: WarmupConfig) -> SimulationConfig {
            SimulationConfig {
                metrics_min_hvac_runtime_fraction: DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
                    .expect("a valid sample start"),
                duration: Duration::seconds(3600),
                time_res: Duration::seconds(60),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 10_000,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: SiteLocationOverride::default(),
                max_consecutive_step_failures: DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: HealthPolicy::default(),
                first_hour_interpolation: FirstHour::default(),
                weather_year: WeatherYear::default(),
                warmup: Warmup::Converge(warmup),
                strict_envelope_lut: false,
                physics_profile: PhysicsProfile::default(),
            }
        }
        fn zero_temperature(config: &mut WarmupConfig) {
            config.temperature_tolerance_c = 0.0;
        }
        fn above_half_temperature(config: &mut WarmupConfig) {
            config.temperature_tolerance_c = 0.51;
        }
        fn zero_loads(config: &mut WarmupConfig) {
            config.loads_tolerance = 0.0;
        }
        fn above_half_loads(config: &mut WarmupConfig) {
            config.loads_tolerance = 0.51;
        }
        fn nonfinite_loads(config: &mut WarmupConfig) {
            config.loads_tolerance = f64::NAN;
        }
        fn zero_min_days(config: &mut WarmupConfig) {
            config.min_days = 0;
        }
        fn zero_max_days(config: &mut WarmupConfig) {
            config.max_days = 0;
        }
        fn min_above_max(config: &mut WarmupConfig) {
            config.min_days = 3;
            config.max_days = 2;
        }
        for (name, mutate) in [
            ("temperature 0.0", zero_temperature),
            ("temperature 0.51", above_half_temperature),
            ("loads 0.0", zero_loads),
            ("loads 0.51", above_half_loads),
            ("loads NaN", nonfinite_loads),
            ("min_days 0", zero_min_days),
            ("max_days 0", zero_max_days),
            ("min above max", min_above_max),
        ] as [(&str, fn(&mut WarmupConfig)); 8]
        {
            let err = build(mutate).unwrap_or_else(|| panic!("{name} must be a config error"));
            assert!(
                err.contains("warmup"),
                "the {name} error names the warmup field: {err}"
            );
        }
        // The boundary values are accepted: (0, 0.5] inclusive of 0.5.
        let ok = config_for_warmup(WarmupConfig {
            temperature_tolerance_c: 0.5,
            loads_tolerance: 0.5,
            ..WarmupConfig::default()
        });
        ok.validate().expect("0.5 is inside the allowed range");
    }

    #[test]
    fn frequency_serde_round_trips_every_variant() {
        // The unit variants are their snake_case strings; `Minutes` is a
        // one-key table. Both spellings are what a config's TOML carries,
        // so the round-trip runs through the embedded form: a table's
        // `frequency` key.
        #[derive(Deserialize)]
        struct Wrapped {
            #[serde(default)]
            frequency: Frequency,
        }
        let cases: [(Frequency, &str); 7] = [
            (Frequency::Timestep, "\"timestep\""),
            (Frequency::Hourly, "\"hourly\""),
            (Frequency::Daily, "\"daily\""),
            (Frequency::Monthly, "\"monthly\""),
            (Frequency::Annual, "\"annual\""),
            (Frequency::RunPeriod, "\"run_period\""),
            (
                Frequency::Minutes(NonZeroU32::new(15).expect("nonzero")),
                "{ minutes = 15 }",
            ),
        ];
        for (frequency, toml) in cases {
            let document = format!("frequency = {toml}");
            let wrapped: Wrapped = toml::from_str(&document).expect("the TOML spelling parses");
            assert_eq!(wrapped.frequency, frequency, "{document}");
        }
        // The bare form, as a JSON document of the same externally tagged
        // shape.
        for (frequency, json) in [
            (Frequency::Timestep, "\"timestep\""),
            (Frequency::Hourly, "\"hourly\""),
            (Frequency::RunPeriod, "\"run_period\""),
            (
                Frequency::Minutes(NonZeroU32::new(15).expect("nonzero")),
                "{\"minutes\":15}",
            ),
        ] {
            assert_eq!(
                serde_json::from_str::<Frequency>(json).expect("the JSON spelling parses"),
                frequency,
                "{json}"
            );
        }
        // The default is the timestep.
        assert_eq!(Frequency::default(), Frequency::Timestep);
        // A minutes value that is not a whole number of minutes is refused
        // by the type: zero does not construct a NonZeroU32, and the
        // frequency's own rule rejects the rest.
        assert!(toml::from_str::<Wrapped>("frequency = { minutes = 0 }").is_err());
    }

    #[test]
    fn minutes_not_dividing_the_hour_is_a_validate_error() {
        let step = Duration::seconds(900);
        for n in [7_u32, 90] {
            let err = Frequency::Minutes(NonZeroU32::new(n).expect("nonzero"))
                .validate(step)
                .expect_err("minutes that do not divide the hour are a validate error");
            let message = err.to_string();
            assert!(
                message.contains(&n.to_string()) && message.contains("divide the hour"),
                "the error names the value and the rule, got: {message}"
            );
        }
        // A whole divisor of the hour whose period still misses the step:
        // 15 minutes at a 600 s step is 1.5 steps.
        let err = Frequency::Minutes(NonZeroU32::new(15).expect("nonzero"))
            .validate(Duration::seconds(600))
            .expect_err("a period that is not a whole number of steps is a validate error");
        let message = err.to_string();
        assert!(message.contains("not a whole multiple"), "got: {message}");
        // The same period at a 300 s and a 900 s step is fine.
        for step_s in [300_i64, 900] {
            Frequency::Minutes(NonZeroU32::new(15).expect("nonzero"))
                .validate(Duration::seconds(step_s))
                .expect("the period tiles the step");
        }
    }

    #[test]
    fn frequency_not_multiple_of_step_is_a_validate_error() {
        // An hourly period at a 7200 s step cannot tile the hour.
        let err = Frequency::Hourly
            .validate(Duration::seconds(7200))
            .expect_err("an hour at a 7200 s step is a validate error");
        assert!(
            err.to_string().contains("not a whole multiple"),
            "got: {err}"
        );
        // Every calendar period is whole days: the timestep must divide a
        // day, so a 7000 s step fails the month and the day alike.
        for frequency in [Frequency::Daily, Frequency::Monthly, Frequency::Annual] {
            frequency
                .validate(Duration::seconds(7000))
                .expect_err("a 7000 s step does not tile a day");
        }
        // The timestep and the run period carry no tiling requirement.
        Frequency::Timestep
            .validate(Duration::seconds(7000))
            .expect("the timestep frequency takes no period check");
        Frequency::RunPeriod
            .validate(Duration::seconds(7000))
            .expect("the run period is one row over whatever the run spans");
        // The ordinary resolutions pass everywhere.
        for frequency in [
            Frequency::Hourly,
            Frequency::Daily,
            Frequency::Monthly,
            Frequency::Annual,
            Frequency::RunPeriod,
        ] {
            frequency
                .validate(Duration::seconds(900))
                .expect("a 900 s step tiles every period");
        }
    }
}
