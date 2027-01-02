//! Fleet memory-accounting primitives.
//!
//! The default per-dwelling charge is calibrated from fresh-process release
//! HEAD measurements recorded in `docs/fleet-performance-measurements.md`
//! under `## Resident Memory Calibration`. Fleet memory accounting consumes
//! this constant and the shared-input estimators; this module is the stable
//! published seam.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::{Arc, Weak};

use arrow::datatypes::Schema;
use hares_core::{Dwelling, DwellingBlueprint};
use hares_input::{ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedSchedule, ParsedWeather};
use hares_types::ProcessMemory;

use crate::fleet::FleetError;

/// The calibrated per-dwelling live-home charge for fleet memory accounting.
///
/// This is the conservative upper envelope of the measured retained
/// per-dwelling slope across the resident archetypes (base, Kiva,
/// multi-zone, DST, EV, PV) at HEAD, taken from the medians of three paired
/// fresh-process release rounds. It is a planning ceiling, not a live RSS
/// reading: the measured slope's process RSS already includes the Rust
/// allocator's overhead and fragmentation residual, and report-row growth,
/// shared inputs, and fixed process/build overhead are accounted separately.
pub const DEFAULT_PER_DWELLING_CHARGE_BYTES: u64 = 1_744_896;

/// A caller-declared accounted-memory ceiling for a fleet.
///
/// Admission tests `accounted_bytes.saturating_add(fixed_reserve_bytes) <=
/// max_bytes`; `accounted_bytes` excludes the fixed reserve. The
/// per-dwelling charge is a planning ceiling, not a live RSS measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    max_bytes: NonZeroU64,
    per_dwelling_bytes: NonZeroU64,
    fixed_reserve_bytes: u64,
}

impl MemoryBudget {
    /// A budget at `max_bytes` using [`DEFAULT_PER_DWELLING_CHARGE_BYTES`]
    /// and no fixed reserve.
    #[must_use]
    pub fn new(max_bytes: NonZeroU64) -> Self {
        let default_charge = NonZeroU64::new(DEFAULT_PER_DWELLING_CHARGE_BYTES)
            .expect("the calibrated default per-dwelling charge is non-zero");
        Self {
            max_bytes,
            per_dwelling_bytes: default_charge,
            fixed_reserve_bytes: 0,
        }
    }

    /// A budget at `max_bytes` with an explicit per-dwelling charge.
    #[must_use]
    pub fn new_with_charge(max_bytes: NonZeroU64, per_dwelling_bytes: NonZeroU64) -> Self {
        Self {
            max_bytes,
            per_dwelling_bytes,
            fixed_reserve_bytes: 0,
        }
    }

    /// Sets the explicit fixed reserve: headroom excluded from
    /// `accounted_bytes` for caller-owned and process-global state.
    #[must_use]
    pub fn with_fixed_reserve(mut self, bytes: u64) -> Self {
        self.fixed_reserve_bytes = bytes;
        self
    }

    /// The accounted-memory ceiling, excluding the fixed reserve.
    #[must_use]
    pub const fn max_bytes(&self) -> u64 {
        self.max_bytes.get()
    }

    /// The accounted charge retained per live dwelling.
    #[must_use]
    pub const fn per_dwelling_bytes(&self) -> u64 {
        self.per_dwelling_bytes.get()
    }

    /// The fixed reserve excluded from `accounted_bytes` and added to every
    /// admission test.
    #[must_use]
    pub const fn fixed_reserve_bytes(&self) -> u64 {
        self.fixed_reserve_bytes
    }
}

/// One accounted-memory component named by a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MemoryComponent {
    /// Parsed inputs and shared blueprint data.
    SharedInputs,
    /// Resident dwellings retained at the per-dwelling charge.
    LiveHomes,
    /// Fold cells and their enum label tables and count buckets.
    FoldCells,
    /// Retained results and full-run resident report recorders.
    Results,
    /// Snapshot and restore transients.
    Checkpoint,
}

impl MemoryComponent {
    /// The component's snake_case name for structured logs and errors.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::SharedInputs => "shared_inputs",
            Self::LiveHomes => "live_homes",
            Self::FoldCells => "fold_cells",
            Self::Results => "results",
            Self::Checkpoint => "checkpoint",
        }
    }
}

impl fmt::Display for MemoryComponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A fleet's accounted memory usage beside the optional diagnostic process
/// reading.
///
/// `accounted_bytes` is the saturating sum of the five accounted components
/// and excludes `fixed_reserve_bytes`. `process_memory` is a diagnostic
/// snapshot read when the usage value is requested; it never participates in
/// admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FleetMemoryUsage {
    pub homes: usize,
    pub live_home_count: usize,
    pub per_dwelling_charge_bytes: u64,
    pub shared_input_bytes: u64,
    pub live_home_bytes: u64,
    pub fold_bytes: u64,
    pub result_bytes: u64,
    pub checkpoint_bytes: u64,
    pub accounted_bytes: u64,
    pub fixed_reserve_bytes: u64,
    pub budget_bytes: Option<u64>,
    pub has_unestimated_shared: bool,
    pub process_memory: ProcessMemory,
}

/// The internal accounted usage before a diagnostic process-memory read is
/// attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FleetMemoryAccount {
    pub(crate) homes: usize,
    pub(crate) live_home_count: usize,
    pub(crate) per_dwelling_charge_bytes: u64,
    pub(crate) shared_input_bytes: u64,
    pub(crate) live_home_bytes: u64,
    pub(crate) fold_bytes: u64,
    pub(crate) result_bytes: u64,
    pub(crate) checkpoint_bytes: u64,
    pub(crate) has_unestimated_shared: bool,
}

impl FleetMemoryAccount {
    /// The saturating accounted total, excluding the fixed reserve.
    #[must_use]
    pub(crate) fn accounted_bytes(&self) -> u64 {
        self.shared_input_bytes
            .saturating_add(self.live_home_bytes)
            .saturating_add(self.fold_bytes)
            .saturating_add(self.result_bytes)
            .saturating_add(self.checkpoint_bytes)
    }

    /// Attaches the diagnostic process-memory reading and the configured
    /// budget fields to form the public usage value.
    #[must_use]
    pub(crate) fn into_usage(self, budget: Option<MemoryBudget>) -> FleetMemoryUsage {
        FleetMemoryUsage {
            homes: self.homes,
            live_home_count: self.live_home_count,
            per_dwelling_charge_bytes: self.per_dwelling_charge_bytes,
            shared_input_bytes: self.shared_input_bytes,
            live_home_bytes: self.live_home_bytes,
            fold_bytes: self.fold_bytes,
            result_bytes: self.result_bytes,
            checkpoint_bytes: self.checkpoint_bytes,
            accounted_bytes: self.accounted_bytes(),
            fixed_reserve_bytes: budget.map_or(0, |budget| budget.fixed_reserve_bytes()),
            budget_bytes: budget.map(|budget| budget.max_bytes()),
            has_unestimated_shared: self.has_unestimated_shared,
            process_memory: hares_types::process_memory(),
        }
    }
}

/// The final usage of a finished run: no live homes, fold, shared inputs or
/// checkpoint transients remain, `result_bytes` is the actual retained
/// result, and the configured budget fields are preserved. The diagnostic
/// `process_memory` reading is taken once here.
#[must_use]
pub(crate) fn finished_memory_usage(
    homes: usize,
    memory_budget: Option<MemoryBudget>,
    result_bytes: u64,
) -> FleetMemoryUsage {
    FleetMemoryAccount {
        homes,
        live_home_count: 0,
        per_dwelling_charge_bytes: memory_budget
            .map_or(DEFAULT_PER_DWELLING_CHARGE_BYTES, |budget| {
                budget.per_dwelling_bytes()
            }),
        shared_input_bytes: 0,
        live_home_bytes: 0,
        fold_bytes: 0,
        result_bytes,
        checkpoint_bytes: 0,
        has_unestimated_shared: false,
    }
    .into_usage(memory_budget)
}

/// Whether `attempted_bytes` fits the budget with its fixed reserve, or the
/// refusal error built once for every over-budget path.
///
/// An unestimable projection always refuses and reports `attempted_bytes` as
/// the sentinel `u64::MAX`; the sentinel is not a measured byte count.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_admission(
    budget: MemoryBudget,
    component: MemoryComponent,
    accounted_bytes: u64,
    attempted_bytes: u64,
    unestimable: bool,
    home_index: Option<usize>,
    bldg_id: Option<i64>,
    homes_admitted: usize,
    detail: String,
) -> Result<(), FleetError> {
    if !unestimable
        && attempted_bytes.saturating_add(budget.fixed_reserve_bytes()) <= budget.max_bytes()
    {
        return Ok(());
    }
    let attempted_bytes = if unestimable {
        u64::MAX
    } else {
        attempted_bytes
    };
    Err(refuse_memory_budget(
        budget,
        component,
        accounted_bytes,
        attempted_bytes,
        home_index,
        bldg_id,
        homes_admitted,
        detail,
    ))
}

/// Builds one [`FleetError::MemoryBudgetExceeded`] and emits the one
/// deterministic structured refusal warning carrying its fields.
#[allow(clippy::too_many_arguments)]
pub(crate) fn refuse_memory_budget(
    budget: MemoryBudget,
    component: MemoryComponent,
    accounted_bytes: u64,
    attempted_bytes: u64,
    home_index: Option<usize>,
    bldg_id: Option<i64>,
    homes_admitted: usize,
    detail: String,
) -> FleetError {
    let budget_bytes = budget.max_bytes();
    let fixed_reserve_bytes = budget.fixed_reserve_bytes();
    tracing::warn!(
        component = component.as_str(),
        budget_bytes,
        accounted_bytes,
        attempted_bytes,
        fixed_reserve_bytes,
        home_index = ?home_index,
        bldg_id = ?bldg_id,
        homes_admitted,
        detail = %detail,
        "fleet memory budget exceeded; refusing the operation"
    );
    FleetError::MemoryBudgetExceeded {
        component,
        budget_bytes,
        accounted_bytes,
        attempted_bytes,
        fixed_reserve_bytes,
        home_index,
        bldg_id,
        homes_admitted,
        detail,
    }
}

/// The maximum home count a budget's available bytes admit at its
/// per-dwelling charge, after the fixed reserve and known shared inputs.
pub(crate) fn max_admitted_homes(budget: MemoryBudget, known_shared_bytes: u64) -> u64 {
    let available = budget
        .max_bytes()
        .saturating_sub(budget.fixed_reserve_bytes())
        .saturating_sub(known_shared_bytes);
    available / budget.per_dwelling_bytes()
}

/// The deduplicating conservative accounting for shared fleet inputs.
///
/// Every `Arc`-owned shared input is counted once by allocation pointer; the
/// small owned portions of each `ParsedInputs` wrapper and each blueprint's
/// separately owned resampled schedule and input-record clone are counted per
/// unique owner; provenance clones do not recount source content already
/// charged through the parsed handles. Forcing tables and lazy grids are
/// counted once across the weather caches and dwellings that retain them. An estimate that saturates
/// at `usize::MAX` marks the
/// accounting unestimated so budgeted admission refuses it as
/// [`MemoryComponent::SharedInputs`].
#[derive(Debug, Default)]
pub(crate) struct SharedInputAccounting {
    bytes: u64,
    has_unestimated: bool,
    hpxml: HashMap<usize, (Weak<ParsedHpxml>, usize)>,
    weather: HashMap<usize, (Weak<ParsedWeather>, usize)>,
    defaults: HashMap<usize, (Weak<ParsedDefaults>, usize)>,
    schedules: HashMap<usize, (Weak<ParsedSchedule>, usize)>,
    resampled_schedules: HashMap<usize, (Weak<hares_input::ScheduleTimeSeries>, usize)>,
    manifests: HashMap<usize, (Weak<hares_input::ZoneManifest>, usize)>,
    weather_series: HashMap<usize, (Weak<hares_input::WeatherTimeSeries>, usize)>,
    resampled_weather: HashMap<usize, (Weak<hares_input::ResampledWeather>, usize)>,
    forcing_tables: HashMap<usize, Weak<hares_input::ForcingTable>>,
    forcing_blocks: HashMap<usize, Weak<hares_input::LazyForcingBlocks>>,
    blueprints: HashMap<usize, Weak<DwellingBlueprint>>,
}

/// Whether the allocation at a recorded address is still alive. Keeping only
/// its weak control block prevents address reuse without retaining the value.
fn live_owner<T>(owner: Option<&Weak<T>>) -> bool {
    owner.is_some_and(|owner| owner.strong_count() > 0)
}

impl SharedInputAccounting {
    /// Adds one dwelling's blueprint shared inputs.
    pub(crate) fn add_dwelling(&mut self, dwelling: &Dwelling) {
        let blueprint = dwelling.blueprint();
        let blueprint_ptr = Arc::as_ptr(blueprint) as usize;
        if live_owner(self.blueprints.get(&blueprint_ptr)) {
            return;
        }
        self.blueprints
            .insert(blueprint_ptr, Arc::downgrade(blueprint));
        let inputs = blueprint.inputs();
        self.add_shared_input_handles(inputs);
        self.add_inputs_owned_remainder(inputs);
        if let Some(weather) = blueprint.resampled_weather() {
            self.add_resampled_weather(&weather);
        }
        if let Some(table) = dwelling.environment.forcing_table() {
            self.add_forcing_table(table);
        }
        if let Some(blocks) = dwelling.environment.forcing_blocks() {
            self.add_forcing_blocks(blocks);
        }
        if let Some(manifest) = blueprint.zone_manifest() {
            let ptr = Arc::as_ptr(manifest) as usize;
            if !live_owner(self.manifests.get(&ptr).map(|(owner, _)| owner)) {
                let estimate = manifest.estimated_memory_bytes();
                self.add_estimate(estimate);
                self.manifests
                    .insert(ptr, (Arc::downgrade(manifest), estimate));
            }
        }
        let schedule = blueprint.resampled_schedule();
        let schedule_ptr = Arc::as_ptr(&schedule) as usize;
        if !live_owner(
            self.resampled_schedules
                .get(&schedule_ptr)
                .map(|(owner, _)| owner),
        ) {
            let estimate = schedule.estimated_memory_bytes();
            self.add_estimate(estimate);
            self.resampled_schedules
                .insert(schedule_ptr, (Arc::downgrade(&schedule), estimate));
        }
        if let Some(records) = blueprint.input_records() {
            self.add_estimate(records.estimated_memory_bytes_excluding_shared_sources());
        }
    }

    /// Adds the parsed-input handles of prepared homes before they build.
    pub(crate) fn add_prepared_inputs(&mut self, inputs: &ParsedInputs) {
        self.add_shared_input_handles(inputs);
        self.add_inputs_owned_remainder(inputs);
    }

    /// Adds the parsed handles a resident construction cache newly retained
    /// since its cursor, including handles cached by a home whose later
    /// preparation or build failed.
    pub(crate) fn add_retained_inputs(&mut self, delta: &hares_input::ParsedInputsDelta) {
        for hpxml in &delta.hpxml {
            self.add_hpxml(hpxml);
        }
        for schedule in &delta.schedules {
            self.add_schedule(schedule);
        }
        for weather in &delta.weather {
            self.add_persistent_weather(weather);
        }
        for defaults in &delta.defaults {
            self.add_persistent_defaults(defaults);
        }
    }

    fn add_weather_series(&mut self, series: &Arc<hares_input::WeatherTimeSeries>) {
        let ptr = Arc::as_ptr(series) as usize;
        if !live_owner(self.weather_series.get(&ptr).map(|(owner, _)| owner)) {
            let estimate = series.estimated_retained_memory_bytes();
            self.add_estimate(estimate);
            self.weather_series
                .insert(ptr, (Arc::downgrade(series), estimate));
        }
    }

    fn add_resampled_weather(&mut self, weather: &Arc<hares_input::ResampledWeather>) {
        let ptr = Arc::as_ptr(weather) as usize;
        if live_owner(self.resampled_weather.get(&ptr).map(|(owner, _)| owner)) {
            return;
        }
        let estimate = weather.estimated_memory_bytes_excluding_series();
        self.add_estimate(estimate);
        self.resampled_weather
            .insert(ptr, (Arc::downgrade(weather), estimate));
        if let Some(series) = weather.materialized_series() {
            self.add_weather_series(series);
        }
    }

    fn add_forcing_table(&mut self, table: &Arc<hares_input::ForcingTable>) {
        let ptr = Arc::as_ptr(table) as usize;
        if !live_owner(self.forcing_tables.get(&ptr)) {
            self.forcing_tables.insert(ptr, Arc::downgrade(table));
            self.add_estimate(table.estimated_memory_bytes());
        }
    }

    fn add_forcing_blocks(&mut self, blocks: &Arc<hares_input::LazyForcingBlocks>) {
        let ptr = Arc::as_ptr(blocks) as usize;
        if live_owner(self.forcing_blocks.get(&ptr)) {
            return;
        }
        self.forcing_blocks.insert(ptr, Arc::downgrade(blocks));
        self.add_estimate(blocks.estimated_memory_bytes_excluding_weather());
        self.add_resampled_weather(blocks.weather());
    }

    /// The accumulated shared-input bytes.
    #[must_use]
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether any shared owner's estimate saturated and cannot be bounded.
    #[must_use]
    pub(crate) fn has_unestimated(&self) -> bool {
        self.has_unestimated
    }

    fn add_shared_input_handles(&mut self, inputs: &ParsedInputs) {
        self.add_hpxml(&inputs.hpxml);
        self.add_persistent_weather(&inputs.weather);
        self.add_schedule(&inputs.schedule);
        self.add_persistent_defaults(&inputs.defaults);
        if let Some(manifest) = &inputs.zone_manifest {
            let ptr = Arc::as_ptr(manifest) as usize;
            if !live_owner(self.manifests.get(&ptr).map(|(owner, _)| owner)) {
                let estimate = manifest.estimated_memory_bytes();
                self.add_estimate(estimate);
                self.manifests
                    .insert(ptr, (Arc::downgrade(manifest), estimate));
            }
        }
    }

    /// Adds the weather and defaults handles a streaming `Fleet` run keeps
    /// parsed for the whole run, deduplicated by `Arc` pointer identity. The
    /// per-chunk HPXML and schedule documents are evicted after each chunk
    /// and are covered by the live-home charge instead of being retained as
    /// shared inputs.
    pub(crate) fn add_persistent_shared_inputs(&mut self, inputs: &ParsedInputs) {
        self.add_persistent_weather(&inputs.weather);
        self.add_persistent_defaults(&inputs.defaults);
    }

    /// Adds one persistent weather handle, even when a later input or the
    /// dwelling build fails before a complete `ParsedInputs` value exists.
    pub(crate) fn add_persistent_weather(&mut self, weather: &Arc<ParsedWeather>) {
        let weather_ptr = Arc::as_ptr(weather) as usize;
        let estimate = weather.estimated_memory_bytes_for_fleet();
        if estimate == usize::MAX {
            self.add_estimate(estimate);
            self.weather
                .insert(weather_ptr, (Arc::downgrade(weather), estimate));
        } else {
            let prior = self
                .weather
                .get(&weather_ptr)
                .map(|(owner, previous)| (owner.strong_count(), *previous));
            match prior {
                Some((0, _)) => {
                    // The old value was dropped; this is a distinct owner, not a
                    // second sample of the old allocation's address.
                    self.add_estimate(estimate);
                    self.weather
                        .insert(weather_ptr, (Arc::downgrade(weather), estimate));
                }
                Some((_, previous)) if estimate > previous => {
                    // A handle first sampled before a dwelling build can gain cache
                    // containers by the later completed-attempt sample. Cached values
                    // are deduplicated separately below; only the handle's own
                    // monotonic container growth is added here.
                    self.add_estimate(estimate - previous);
                    self.weather.get_mut(&weather_ptr).expect("prior exists").1 = estimate;
                }
                Some(_) => {}
                None => {
                    self.add_estimate(estimate);
                    self.weather
                        .insert(weather_ptr, (Arc::downgrade(weather), estimate));
                }
            }
        }
        if let Some(series) = weather.series() {
            self.add_weather_series(&series);
        }
        for series in weather.retained_eager_series() {
            self.add_weather_series(&series);
        }
        for weather in weather.retained_resampled_grids() {
            self.add_resampled_weather(&weather);
        }
        for table in weather.retained_forcing_tables() {
            self.add_forcing_table(&table);
        }
        for blocks in weather.retained_forcing_blocks() {
            self.add_forcing_blocks(&blocks);
        }
    }

    /// Adds one persistent defaults handle independently of the other inputs.
    pub(crate) fn add_persistent_defaults(&mut self, defaults: &Arc<ParsedDefaults>) {
        let defaults_ptr = Arc::as_ptr(defaults) as usize;
        if !live_owner(self.defaults.get(&defaults_ptr).map(|(owner, _)| owner)) {
            let estimate = defaults.estimated_memory_bytes();
            self.add_estimate(estimate);
            self.defaults
                .insert(defaults_ptr, (Arc::downgrade(defaults), estimate));
        }
    }

    fn add_hpxml(&mut self, hpxml: &Arc<ParsedHpxml>) {
        let ptr = Arc::as_ptr(hpxml) as usize;
        if !live_owner(self.hpxml.get(&ptr).map(|(owner, _)| owner)) {
            let estimate = hpxml.estimated_memory_bytes();
            self.add_estimate(estimate);
            self.hpxml.insert(ptr, (Arc::downgrade(hpxml), estimate));
        }
    }

    fn add_schedule(&mut self, schedule: &Arc<ParsedSchedule>) {
        let ptr = Arc::as_ptr(schedule) as usize;
        if !live_owner(self.schedules.get(&ptr).map(|(owner, _)| owner)) {
            let estimate = schedule.estimated_memory_bytes();
            self.add_estimate(estimate);
            self.schedules
                .insert(ptr, (Arc::downgrade(schedule), estimate));
        }
    }

    /// The parsed-input wrapper's own allocation and small owned fields: its
    /// struct, climate-zone strings and warning (including the input records
    /// it carries), without re-walking the shared handle estimators.
    fn add_inputs_owned_remainder(&mut self, inputs: &ParsedInputs) {
        let mut bytes = std::mem::size_of::<ParsedInputs>();
        if let Some(zone) = &inputs.effective_climate_zone {
            bytes = bytes
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(zone.capacity());
        }
        if let Some(records) = inputs.records() {
            bytes = bytes.saturating_add(records.estimated_memory_bytes_excluding_shared_sources());
        }
        if let Some(warning) = &inputs.climate_zone_warning {
            bytes = bytes
                .saturating_add(std::mem::size_of::<hares_types::Warning>())
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(warning.message.capacity())
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(warning.source.len());
        }
        self.add_estimate(bytes);
    }

    /// Adds a shared-input estimate. A saturating `usize::MAX` estimate or a
    /// checked-add overflow marks the accounting unestimated and never wraps.
    pub(crate) fn add_estimate(&mut self, estimate: usize) {
        if estimate == usize::MAX {
            self.has_unestimated = true;
            return;
        }
        let Ok(estimate) = u64::try_from(estimate) else {
            self.has_unestimated = true;
            return;
        };
        let Some(sum) = self.bytes.checked_add(estimate) else {
            self.bytes = u64::MAX;
            self.has_unestimated = true;
            return;
        };
        self.bytes = sum;
    }
}

/// Conservative bytes for one resident dwelling's full-run `Destination::Memory`
/// recorder projection: every memory report's projected rows (the same
/// `timestep_count()` projection `max_memory_rows` validates) plus one
/// preallocated recorder chunk, times a conservative row width.
///
/// Returns `None` when a schema carries a non-fixed-width type or the
/// arithmetic overflows, which budgeted admission refuses as
/// [`MemoryComponent::Results`] with the recorder remediation detail.
#[must_use]
pub(crate) fn projected_recorder_bytes(dwelling: &Dwelling) -> Option<u64> {
    let rows = u64::try_from(dwelling.sim_config().timestep_count()).ok()?;
    let mut total = 0u64;
    for recorder in &dwelling.recorders {
        if !recorder.is_memory() {
            continue;
        }
        let width = conservative_row_width(recorder.schema())?;
        // A memory recorder preallocates one chunk of row buffers at
        // construction and after every flush, beside the batches retained
        // for the full run. Include that capacity even for a short run.
        let retained_rows = rows.checked_add(u64::try_from(recorder.chunk_size()).ok()?)?;
        let bytes = retained_rows.checked_mul(width)?;
        total = total.checked_add(bytes)?;
    }
    Some(total)
}

/// A conservative bytes-per-row width for a recorder schema: each fixed-width
/// field's Arrow primitive width, one byte per field for validity/alignment,
/// rounded up, doubled for Arrow buffer-builder capacity growth.
///
/// Returns `None` for variable-width or nested types, whose per-row size is
/// not estimable from the schema alone.
#[must_use]
pub(crate) fn conservative_row_width(schema: &Schema) -> Option<u64> {
    let mut width = 0u64;
    for field in schema.fields() {
        let primitive = u64::try_from(field.data_type().primitive_width()?).ok()?;
        width = width.checked_add(primitive)?.checked_add(1)?;
    }
    width.checked_mul(2)
}

/// The remediation detail attached to a [`MemoryComponent::Results`] refusal.
#[must_use]
pub(crate) fn results_remediation_detail(dwelling: &Dwelling) -> String {
    let cap = dwelling
        .sim_config()
        .max_memory_rows
        .map_or_else(|| "none".to_string(), |cap| cap.to_string());
    format!(
        "resident Destination::Memory report growth cannot be settled within the memory \
         budget (max_memory_rows cap: {cap}): stream the report to a Parquet or Csv \
         destination, attach a callback, or raise the memory budget"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(max: u64, charge: u64, reserve: u64) -> MemoryBudget {
        MemoryBudget::new_with_charge(
            NonZeroU64::new(max).expect("nonzero max"),
            NonZeroU64::new(charge).expect("nonzero charge"),
        )
        .with_fixed_reserve(reserve)
    }

    #[test]
    fn default_budget_uses_the_calibrated_charge_and_no_reserve() {
        let budget = MemoryBudget::new(NonZeroU64::new(10_000_000).expect("nonzero"));
        assert_eq!(budget.max_bytes(), 10_000_000);
        assert_eq!(
            budget.per_dwelling_bytes(),
            DEFAULT_PER_DWELLING_CHARGE_BYTES
        );
        assert_eq!(budget.fixed_reserve_bytes(), 0);
    }

    #[test]
    fn new_with_charge_and_reserve_round_trip() {
        let budget = budget(20_000_000, 500_000, 1_000_000);
        assert_eq!(budget.max_bytes(), 20_000_000);
        assert_eq!(budget.per_dwelling_bytes(), 500_000);
        assert_eq!(budget.fixed_reserve_bytes(), 1_000_000);
    }

    #[test]
    fn memory_components_have_the_exact_five_snake_case_names() {
        let names: Vec<&str> = [
            MemoryComponent::SharedInputs,
            MemoryComponent::LiveHomes,
            MemoryComponent::FoldCells,
            MemoryComponent::Results,
            MemoryComponent::Checkpoint,
        ]
        .iter()
        .map(MemoryComponent::as_str)
        .collect();
        assert_eq!(
            names,
            [
                "shared_inputs",
                "live_homes",
                "fold_cells",
                "results",
                "checkpoint"
            ]
        );
    }

    #[test]
    fn accounted_bytes_excludes_the_fixed_reserve() {
        let account = FleetMemoryAccount {
            homes: 2,
            live_home_count: 2,
            per_dwelling_charge_bytes: 100,
            shared_input_bytes: 50,
            live_home_bytes: 200,
            fold_bytes: 10,
            result_bytes: 20,
            checkpoint_bytes: 5,
            has_unestimated_shared: false,
        };
        assert_eq!(account.accounted_bytes(), 285);
        let usage = account.into_usage(Some(budget(1000, 100, 75)));
        assert_eq!(usage.accounted_bytes, 285);
        assert_eq!(usage.fixed_reserve_bytes, 75);
        assert_eq!(usage.budget_bytes, Some(1000));
        assert_eq!(usage.accounted_bytes + usage.fixed_reserve_bytes, 360);
    }

    #[test]
    fn accounted_components_saturate_instead_of_wrapping() {
        let account = FleetMemoryAccount {
            homes: usize::MAX,
            live_home_count: usize::MAX,
            per_dwelling_charge_bytes: u64::MAX,
            shared_input_bytes: u64::MAX - 10,
            live_home_bytes: u64::MAX,
            fold_bytes: 100,
            result_bytes: 100,
            checkpoint_bytes: 100,
            has_unestimated_shared: false,
        };
        assert_eq!(account.accounted_bytes(), u64::MAX);
    }

    #[test]
    fn admission_allows_exact_fit_and_refuses_one_byte_over_with_reserve() {
        let budget = budget(1_000, 100, 100);
        assert!(
            check_admission(
                budget,
                MemoryComponent::LiveHomes,
                800,
                900,
                false,
                None,
                None,
                1,
                "exact fit".to_string(),
            )
            .is_ok()
        );
        let err = check_admission(
            budget,
            MemoryComponent::LiveHomes,
            800,
            901,
            false,
            None,
            None,
            1,
            "one byte over".to_string(),
        )
        .expect_err("over budget");
        match err {
            FleetError::MemoryBudgetExceeded {
                component,
                budget_bytes,
                accounted_bytes,
                attempted_bytes,
                fixed_reserve_bytes,
                ..
            } => {
                assert_eq!(component, MemoryComponent::LiveHomes);
                assert_eq!(budget_bytes, 1_000);
                assert_eq!(accounted_bytes, 800);
                assert_eq!(attempted_bytes, 901);
                assert_eq!(fixed_reserve_bytes, 100);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn admission_saturates_attempted_plus_reserve() {
        let budget = budget(u64::MAX - 1, 100, 100);
        let err = check_admission(
            budget,
            MemoryComponent::LiveHomes,
            u64::MAX - 1,
            u64::MAX,
            false,
            None,
            None,
            1,
            "saturated".to_string(),
        )
        .expect_err("saturated accounting cannot fit");
        assert!(matches!(
            err,
            FleetError::MemoryBudgetExceeded {
                attempted_bytes: u64::MAX,
                fixed_reserve_bytes: 100,
                ..
            }
        ));
    }

    #[test]
    fn unestimated_shared_refuses_even_with_a_reserve_and_max_budget() {
        let budget = budget(u64::MAX, 100, 16_777_216);
        let err = check_admission(
            budget,
            MemoryComponent::SharedInputs,
            0,
            u64::MAX,
            true,
            None,
            None,
            0,
            "unestimated shared inputs".to_string(),
        )
        .expect_err("unestimated shared inputs always refuse");
        match err {
            FleetError::MemoryBudgetExceeded {
                component,
                budget_bytes,
                fixed_reserve_bytes,
                ..
            } => {
                assert_eq!(component, MemoryComponent::SharedInputs);
                assert_eq!(budget_bytes, u64::MAX);
                assert_eq!(fixed_reserve_bytes, 16_777_216);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn max_admitted_homes_respects_reserve_and_known_shared_bytes() {
        let budget = budget(1_000, 100, 200);
        assert_eq!(max_admitted_homes(budget, 0), 8);
        assert_eq!(max_admitted_homes(budget, 300), 5);
        assert_eq!(max_admitted_homes(budget, 900), 0);
        assert_eq!(max_admitted_homes(budget, 2_000), 0);
    }

    #[test]
    fn shared_input_accounting_marks_saturated_and_overflowed_estimates_unestimated() {
        let mut saturated = SharedInputAccounting::default();
        assert!(!saturated.has_unestimated());
        saturated.add_estimate(usize::MAX);
        assert!(saturated.has_unestimated());
        assert_eq!(saturated.bytes(), 0);

        #[cfg(target_pointer_width = "64")]
        {
            let mut overflowed = SharedInputAccounting::default();
            overflowed.add_estimate(usize::MAX - 1);
            assert!(!overflowed.has_unestimated());
            assert_eq!(overflowed.bytes(), u64::MAX - 1);
            overflowed.add_estimate(2);
            assert!(overflowed.has_unestimated());
            assert_eq!(overflowed.bytes(), u64::MAX);
            let budget = budget(u64::MAX, 100, 0);
            let err = check_admission(
                budget,
                MemoryComponent::SharedInputs,
                overflowed.bytes(),
                u64::MAX,
                overflowed.has_unestimated(),
                None,
                None,
                0,
                "overflowed shared inputs".to_string(),
            )
            .expect_err("overflowed shared accounting refuses");
            assert!(matches!(
                err,
                FleetError::MemoryBudgetExceeded {
                    component: MemoryComponent::SharedInputs,
                    attempted_bytes: u64::MAX,
                    ..
                }
            ));
        }
    }

    #[test]
    fn shared_accounting_does_not_confuse_reused_arc_addresses() {
        let first = Arc::new(hares_input::ForcingTable::from_rows(Vec::new()));
        let first_ptr = Arc::as_ptr(&first) as usize;
        let estimate = first.estimated_memory_bytes();
        let mut accounting = SharedInputAccounting::default();
        accounting.add_forcing_table(&first);
        drop(first);
        let initial = accounting.bytes();
        assert_eq!(initial, u64::try_from(estimate).unwrap());

        let mut expected = initial;
        for _ in 0..128 {
            let table = Arc::new(hares_input::ForcingTable::from_rows(Vec::new()));
            accounting.add_forcing_table(&table);
            expected = expected.saturating_add(u64::try_from(estimate).unwrap());
            assert_eq!(
                accounting.bytes(),
                expected,
                "every distinct allocation must be charged, including one at a reused address"
            );
        }
        // Weak identity tracking reserves the old control block without
        // keeping the dropped table alive.
        let owner = accounting
            .forcing_tables
            .get(&first_ptr)
            .expect("the first owner remains tracked");
        assert_eq!(owner.strong_count(), 0, "the table itself was dropped");
    }

    #[test]
    fn conservative_row_width_counts_fixed_width_columns_and_rejects_variable_width() {
        use arrow::datatypes::{DataType, Field, TimeUnit};
        let fixed = Schema::new(vec![
            Field::new(
                "Time",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("value", DataType::Float64, true),
        ]);
        // (8 + 1 + 8 + 1) * 2 growth allowance.
        assert_eq!(conservative_row_width(&fixed), Some(36));

        let variable = Schema::new(vec![Field::new("label", DataType::Utf8, true)]);
        assert_eq!(conservative_row_width(&variable), None);
    }
}
