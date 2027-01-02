//! Streaming batch-simulation memory-budget enforcement.
//!
//! The budgeted `Fleet::simulate_with_options` path tracks the shared parsed
//! inputs, the running fold's accounted cells, and the retained per-home
//! result rows, and checks each phase before its owning mutation. The
//! unbudgeted path never constructs this state.

use std::sync::{Arc, Mutex, PoisonError};

use hares_input::{ParsedDefaults, ParsedInputs, ParsedWeather};

use crate::memory::{
    MemoryBudget, MemoryComponent, SharedInputAccounting, check_admission, refuse_memory_budget,
};

use super::Result;

/// Thread-safe accumulator for the shared parsed-input estimate while one
/// budgeted streaming chunk builds its homes in parallel.
pub(super) struct SharedInputObserver {
    inner: Mutex<SharedInputAccounting>,
}

impl SharedInputObserver {
    fn new() -> Self {
        Self {
            inner: Mutex::new(SharedInputAccounting::default()),
        }
    }

    /// Records every cached value resolved by a completed build attempt.
    pub(super) fn record_inputs(&self, inputs: &ParsedInputs) {
        let mut accounting = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        accounting.add_persistent_shared_inputs(inputs);
    }

    /// Records a weather handle as soon as it enters the persistent cache,
    /// before a later input or dwelling build can fail.
    pub(super) fn record_weather(&self, weather: &Arc<ParsedWeather>) {
        let mut accounting = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        accounting.add_persistent_weather(weather);
    }

    /// Records a defaults handle as soon as it enters the persistent cache.
    pub(super) fn record_defaults(&self, defaults: &Arc<ParsedDefaults>) {
        let mut accounting = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        accounting.add_persistent_defaults(defaults);
    }

    fn bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes()
    }

    fn has_unestimated(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .has_unestimated()
    }
}

/// Accounted-memory state for one budgeted streaming `Fleet` simulation.
pub(super) struct SimulationBudget {
    budget: MemoryBudget,
    shared: SharedInputObserver,
    fold_bytes: u64,
    results_bytes: u64,
    sink_bytes: u64,
    last_shared_bytes: u64,
}

impl SimulationBudget {
    pub(super) fn new(budget: MemoryBudget) -> Self {
        Self {
            budget,
            shared: SharedInputObserver::new(),
            fold_bytes: 0,
            results_bytes: 0,
            sink_bytes: 0,
            last_shared_bytes: 0,
        }
    }

    pub(super) fn shared(&self) -> &SharedInputObserver {
        &self.shared
    }

    fn accounted_without_sink(&self) -> u64 {
        self.shared
            .bytes()
            .saturating_add(self.fold_bytes)
            .saturating_add(self.results_bytes)
    }

    fn accounted_without_outcomes(&self) -> u64 {
        self.accounted_without_sink()
            .saturating_add(self.sink_bytes)
    }

    /// Records the sink's conservatively reported retained bytes at a chunk
    /// boundary. Replaces the previous reading rather than accumulating it.
    pub(super) fn set_sink_bytes(&mut self, bytes: u64) {
        self.sink_bytes = bytes;
    }

    /// Checks and records the latest sink reading before an early return or
    /// `finish`, including zero-weight and failure-raising exits.
    pub(super) fn check_sink_bytes(&mut self, bytes: u64, homes_admitted: usize) -> Result<()> {
        let accounted = self.accounted_without_outcomes();
        let attempted = self.accounted_without_sink().saturating_add(bytes);
        self.sink_bytes = bytes;
        check_admission(
            self.budget,
            MemoryComponent::Results,
            accounted,
            attempted,
            false,
            None,
            None,
            homes_admitted,
            "the sink's retained bytes after the final chunk exceed the memory budget".to_string(),
        )
    }

    /// Records a retained result-row allocation growth.
    pub(super) fn add_result_bytes(&mut self, bytes: u64) {
        self.results_bytes = self.results_bytes.saturating_add(bytes);
    }

    /// Records the fold growth a completed `fold_home` added.
    pub(super) fn add_fold_bytes(&mut self, bytes: u64) {
        self.fold_bytes = self.fold_bytes.saturating_add(bytes);
    }

    /// Pre-chunk projection: shared inputs plus the chunk's live-home charge
    /// plus retained results and fold cells, before any home in the chunk
    /// runs. Shared growth is attributed to `SharedInputs`, retained
    /// results/sink growth to `Results`, and only the chunk's live-home charge
    /// to `LiveHomes`.
    pub(super) fn check_pre_chunk(
        &self,
        chunk_len: usize,
        chunk_start: usize,
        first_bldg_id: i64,
        homes_admitted: usize,
    ) -> Result<()> {
        let shared_bytes = self.shared.bytes();
        let unestimated = self.shared.has_unestimated();
        let before_shared = self.last_shared_bytes;
        let accounted = self.accounted_without_outcomes();
        let charge = self.budget.per_dwelling_bytes();
        let (live_bytes, overflow) = match u64::try_from(chunk_len)
            .ok()
            .and_then(|len| len.checked_mul(charge))
        {
            Some(bytes) => (bytes, false),
            None => (u64::MAX, true),
        };
        if unestimated {
            return Err(refuse_memory_budget(
                self.budget,
                MemoryComponent::SharedInputs,
                accounted,
                u64::MAX,
                Some(chunk_start),
                Some(first_bldg_id),
                homes_admitted,
                "shared input memory cannot be estimated: a shared owner's estimate saturated; \
                 budgeted admission refuses unestimated shared inputs"
                    .to_string(),
            ));
        }
        if shared_bytes > before_shared {
            let accounted_before_shared = before_shared
                .saturating_add(self.fold_bytes)
                .saturating_add(self.results_bytes)
                .saturating_add(self.sink_bytes);
            check_admission(
                self.budget,
                MemoryComponent::SharedInputs,
                accounted_before_shared,
                accounted,
                false,
                Some(chunk_start),
                Some(first_bldg_id),
                homes_admitted,
                format!(
                    "shared inputs loaded for the chunk starting at home {chunk_start} raise \
                     the accounted projection above the memory budget"
                ),
            )?;
        }
        let without_sink = self.accounted_without_sink();
        check_admission(
            self.budget,
            MemoryComponent::Results,
            without_sink,
            accounted,
            false,
            Some(chunk_start),
            Some(first_bldg_id),
            homes_admitted,
            "retained results and sink bytes before the chunk exceed the memory budget".to_string(),
        )?;
        let attempted = accounted.saturating_add(live_bytes);
        check_admission(
            self.budget,
            MemoryComponent::LiveHomes,
            accounted,
            attempted,
            overflow,
            Some(chunk_start),
            Some(first_bldg_id),
            homes_admitted,
            if overflow {
                "the streaming chunk's live-home charge overflows the accounted arithmetic"
                    .to_string()
            } else {
                format!(
                    "the chunk of {chunk_len} live home(s) at {charge} B each, beside \
                     {shared_bytes} B shared, the running fold and retained results, exceeds the \
                     memory budget"
                )
            },
        )
    }

    /// Post-outcome check: first the shared-input growth the chunk's builds
    /// added, then the actual in-flight outcome tables and fields, before any
    /// outcome folds.
    pub(super) fn check_after_outcomes(
        &mut self,
        outcomes_bytes: u64,
        chunk_start: usize,
        first_bldg_id: i64,
        homes_admitted: usize,
    ) -> Result<()> {
        let shared_bytes = self.shared.bytes();
        let unestimated = self.shared.has_unestimated();
        let before_shared = self.last_shared_bytes;
        let accounted = shared_bytes
            .saturating_add(self.fold_bytes)
            .saturating_add(self.results_bytes)
            .saturating_add(self.sink_bytes);
        let accounted_before_shared = before_shared
            .saturating_add(self.fold_bytes)
            .saturating_add(self.results_bytes)
            .saturating_add(self.sink_bytes);
        if unestimated || shared_bytes > before_shared {
            check_admission(
                self.budget,
                MemoryComponent::SharedInputs,
                accounted_before_shared,
                accounted,
                unestimated,
                Some(chunk_start),
                Some(first_bldg_id),
                homes_admitted,
                if unestimated {
                    "a shared input owner's estimate saturated; budgeted admission refuses \
                     unestimated shared inputs"
                        .to_string()
                } else {
                    format!(
                        "shared inputs after building the chunk starting at home {chunk_start} \
                         raise the accounted projection above the memory budget"
                    )
                },
            )?;
        }
        self.last_shared_bytes = shared_bytes;
        let attempted = accounted.saturating_add(outcomes_bytes);
        check_admission(
            self.budget,
            MemoryComponent::Results,
            accounted,
            attempted,
            false,
            Some(chunk_start),
            Some(first_bldg_id),
            homes_admitted,
            format!(
                "the in-flight outcomes of the chunk starting at home {chunk_start} \
                 (reduced period tables and fields) raise the accounted projection above the \
                 memory budget"
            ),
        )?;
        Ok(())
    }

    /// Pre-`fold_home` check: fold-cell growth before the fold mutates.
    pub(super) fn check_fold_growth(
        &self,
        pending_outcomes_bytes: u64,
        growth: u64,
        home_index: usize,
        bldg_id: i64,
        homes_admitted: usize,
    ) -> Result<()> {
        let accounted = self
            .accounted_without_outcomes()
            .saturating_add(pending_outcomes_bytes);
        let attempted = accounted.saturating_add(growth);
        check_admission(
            self.budget,
            MemoryComponent::FoldCells,
            accounted,
            attempted,
            false,
            Some(home_index),
            Some(bldg_id),
            homes_admitted,
            format!(
                "folding home {home_index} grows the fold cells, enum count vectors and schema \
                 containers beyond the memory budget"
            ),
        )
    }

    /// Pre-allocation check for a result-side allocation (a merged home's
    /// reconstructed reduced table, its row-builder growth, or its diagnostic
    /// homes table), with any current transient table bytes carried as
    /// `pending_outcomes_bytes`.
    pub(super) fn check_result_growth(
        &self,
        pending_outcomes_bytes: u64,
        growth: u64,
        home_index: Option<usize>,
        bldg_id: Option<i64>,
        homes_admitted: usize,
        detail: String,
    ) -> Result<()> {
        let accounted = self
            .accounted_without_outcomes()
            .saturating_add(pending_outcomes_bytes);
        let attempted = accounted.saturating_add(growth);
        check_admission(
            self.budget,
            MemoryComponent::Results,
            accounted,
            attempted,
            false,
            home_index,
            bldg_id,
            homes_admitted,
            detail,
        )
    }

    /// Pre-allocation check for one opt-in failure string retained by
    /// `raise_on_failure`, charged to [`MemoryComponent::Results`].
    pub(super) fn check_failure_string_growth(
        &self,
        pending_outcomes_bytes: u64,
        growth: u64,
        home_index: usize,
        bldg_id: i64,
        homes_admitted: usize,
    ) -> Result<()> {
        let accounted = self
            .accounted_without_outcomes()
            .saturating_add(pending_outcomes_bytes);
        let attempted = accounted.saturating_add(growth);
        check_admission(
            self.budget,
            MemoryComponent::Results,
            accounted,
            attempted,
            false,
            Some(home_index),
            Some(bldg_id),
            homes_admitted,
            format!(
                "retaining the failed home {bldg_id}'s opt-in failure string exceeds the memory \
                 budget"
            ),
        )
    }

    /// Checks the diagnostic homes table a zero-covered-weight error retains,
    /// before the table's Arrow builders allocate it.
    pub(super) fn check_no_covered_weight(
        &self,
        homes_growth: u64,
        homes_admitted: usize,
    ) -> Result<()> {
        let accounted = self.accounted_without_outcomes();
        let attempted = accounted.saturating_add(homes_growth);
        check_admission(
            self.budget,
            MemoryComponent::Results,
            accounted,
            attempted,
            false,
            None,
            None,
            homes_admitted,
            "building the zero-covered-weight error's homes Arrow table exceeds the memory \
             budget"
                .to_string(),
        )
    }

    /// Pre-`FleetFold::finish` check: final Arrow table growth before the
    /// fold is consumed.
    pub(super) fn check_finish(&self, finish_growth: u64, homes_admitted: usize) -> Result<()> {
        let accounted = self.accounted_without_outcomes();
        let attempted = accounted.saturating_add(finish_growth);
        check_admission(
            self.budget,
            MemoryComponent::Results,
            accounted,
            attempted,
            false,
            None,
            None,
            homes_admitted,
            "building the final aggregate and covered-weight Arrow tables exceeds the memory \
             budget"
                .to_string(),
        )
    }
}
