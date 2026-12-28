//! The output row plan: selections frozen once, written by index per step.
//!
//! A run's output columns are fixed for the life of the run, so the
//! name-to-position mapping is resolved exactly once, at freeze, into a
//! [`RowPlan`]; the per-step path writes values by precomputed index and
//! never looks a column name up. The plan-input surface is
//! [`VariableSurface`]: the catalogue's variable names in producer-slot
//! order. The catalogue derives the run's schema, and [`SchemaSurface`]
//! provides the surface from it; the catalogue can implement the typed
//! form of the same seam without touching the plan builder.

use arrow::datatypes::Schema;

use super::catalogue::Catalogue;
use hares_types::Unit;

use hares_input::Selection;

/// The variables a row plan freezes from, in producer-slot (schema) order.
/// The minimal plan-input seam: the catalogue's typed surface implements
/// this over its schema-ordered `VariableDef` slice; [`SchemaSurface`]
/// provides it from the output schema.
pub trait VariableSurface {
    /// The variable names, in producer-slot (schema) order.
    fn variable_names(&self) -> Vec<&str>;

    /// The variables' declared reporting units, in the same order: the
    /// row plan converts each written value from SI with the column's
    /// own unit (the one reporting conversion).
    fn variable_units(&self) -> Vec<Unit>;

    /// The producer-slot index of the diagnostics block's first variable,
    /// when the surface carries the block. The block is a contiguous
    /// suffix of the schema's variables; a verbosity preset spans the
    /// slots before it, the diagnostics selection the slots from it.
    fn diagnostics_offset(&self) -> Option<usize>;
}

/// The schema-built variable surface: the output schema's value columns in
/// schema order (the timestamp column excluded). The diagnostics block,
/// when the schema carries it, is reported through
/// [`VariableSurface::diagnostics_offset`]: the schema's diagnostics
/// fields carry the block's metadata marker.
pub struct SchemaSurface {
    names: Vec<String>,
    /// The variables' declared reporting units, in the names' order: the
    /// schema fields' own `unit` metadata.
    units: Vec<Unit>,
    /// The index of the first diagnostics field among the value columns,
    /// when the schema carries the block.
    diagnostics_start: Option<usize>,
}

impl SchemaSurface {
    /// Builds the surface from a schema, skipping the timestamp column:
    /// recorder rows address the value columns only. The diagnostics
    /// offset is read from the schema's own diagnostics field marker.
    pub fn new(schema: &Schema) -> Self {
        let mut diagnostics_start = None;
        let mut names = Vec::new();
        let mut units = Vec::new();
        for (idx, field) in schema.fields().iter().skip(1).enumerate() {
            if diagnostics_start.is_none()
                && field
                    .metadata()
                    .contains_key(super::catalogue::DIAGNOSTICS_METADATA_KEY)
            {
                diagnostics_start = Some(idx);
            }
            names.push(field.name().clone());
            units.push(
                field
                    .metadata()
                    .get("unit")
                    .and_then(|symbol| Unit::from_symbol(symbol))
                    .unwrap_or(Unit::None),
            );
        }
        Self {
            names,
            units,
            diagnostics_start,
        }
    }
}

impl VariableSurface for SchemaSurface {
    fn variable_names(&self) -> Vec<&str> {
        self.names.iter().map(String::as_str).collect()
    }

    fn variable_units(&self) -> Vec<Unit> {
        self.units.clone()
    }

    fn diagnostics_offset(&self) -> Option<usize> {
        self.diagnostics_start
    }
}

/// Why a selection list cannot freeze into a row plan.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowPlanError {
    /// A `Named` selection carried names the surface does not carry, each
    /// with up to three nearest surface names by edit distance (ties by
    /// surface order).
    #[error("unknown output variables: {0}")]
    UnknownNames(String),
    /// A `Pattern` selection matched no variable.
    #[error("output pattern '{0}' matches no variable")]
    EmptyPattern(String),
    /// A `Diagnostics` selection against a surface that carries no
    /// diagnostics block: the run did not request the diagnostics, so the
    /// schema has none to select.
    #[error("diagnostics selection: the schema carries no diagnostics block")]
    NoDiagnostics,
    /// A `Named` selection requested one or more observe-only variables in a
    /// build compiled without the `observe` feature.
    #[error("output variables require the 'observe' feature: {0}")]
    ObserveFeatureRequired(String),
}

/// The frozen write plan for a run's output rows.
///
/// Built once at freeze from a list of selections: the union of the
/// selected variables mapped to producer slots, one reused row, a validity
/// bitset and the row's local timestamp, addressed by index. Each selection
/// holds its projection (the slot indices of its variables, in selection
/// order). The producers write the union row through the plan; nothing on
/// the write path sees a column name or a hash map.
///
/// A slot the producers do not write in a step stays invalid and reads as
/// null downstream: a not-applicable value is null, never a substituted
/// 0.0. A declared-not-nullable variable a producer claims and did not
/// write is a wiring defect the step reports (the producer bindings carry
/// that gate's slots).
#[derive(Debug, Default, Clone)]
pub struct RowPlan {
    slots: usize,
    /// Per-slot declared reporting unit: the write applies the unit's
    /// one `from_si` conversion (B-14's run-state commit), so every
    /// producer writes SI and every report row reads its column's
    /// declared unit.
    units: Vec<Unit>,
    /// The reused union row: one slot per producer slot, zeroed per step.
    row: Vec<f64>,
    /// Per-slot validity over the row, cleared with it each step: a clear
    /// bit reads as null in every batch the step flushes.
    validity: Vec<u64>,
    /// The current row's timestamp as UTC epoch seconds, stamped per step.
    /// Not a local-epoch stamp: the offset the run's row timestamps carry
    /// is not applied here (the row's own timestamp column carries it);
    /// nothing reading this field may assume local epoch seconds.
    local_timestamp: i64,
    /// One projection per selection, in selection order: slot indices.
    projections: Vec<Vec<usize>>,
}

impl RowPlan {
    /// Freezes a row plan: resolves every selection against `surface` and
    /// unions the selected variables into producer slots. At this entry the
    /// producer slots are the output schema's value columns, in schema
    /// order, so each projection lists slot indices into the run row.
    ///
    /// # Errors
    ///
    /// [`RowPlanError::UnknownNames`] when a `Named` selection names a
    /// variable the surface does not carry, and
    /// [`RowPlanError::EmptyPattern`] when a `Pattern` selection matches
    /// nothing.
    pub fn build(
        selections: &[Selection],
        surface: &dyn VariableSurface,
    ) -> Result<Self, RowPlanError> {
        let names = surface.variable_names();
        let diagnostics_start = surface.diagnostics_offset();
        let mut projections = Vec::with_capacity(selections.len());
        for selection in selections {
            let projection = match selection {
                // The preset is materialized by the surface: the schema (or
                // catalogue view) is built at the selected verbosity, so the
                // selection spans the slots before the diagnostics block.
                Selection::Verbosity(_) => (0..diagnostics_start.unwrap_or(names.len())).collect(),
                Selection::Named(selected) => resolve_named(selected, &names)?,
                Selection::Pattern(pattern) => {
                    let matched: Vec<usize> = names
                        .iter()
                        .enumerate()
                        .filter(|(_, name)| glob_match(pattern, name))
                        .map(|(slot, _)| slot)
                        .collect();
                    if matched.is_empty() {
                        return Err(RowPlanError::EmptyPattern(pattern.clone()));
                    }
                    matched
                }
                // The diagnostics block: the slots from the block's first
                // variable to the end of the schema, in schema order.
                Selection::Diagnostics => match diagnostics_start {
                    Some(start) => (start..names.len()).collect(),
                    None => return Err(RowPlanError::NoDiagnostics),
                },
            };
            projections.push(projection);
        }
        let units = surface.variable_units();
        let slots = names.len();
        Ok(Self {
            slots,
            units,
            row: vec![0.0; slots],
            validity: vec![0; validity_word_count(slots)],
            local_timestamp: 0,
            projections,
        })
    }

    /// The producer-slot count (the union row's width).
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Appends hidden producer columns after the frozen prefix: the
    /// catalogue fields a mid-run roster mutation introduced that no report
    /// projects. Existing slots, units, projections, row values and
    /// validity bits stay at their exact indices; the new slots start zeroed
    /// and invalid, and are written by the producers only. Called on a
    /// clone while planning a roster change so a rejected plan leaves the
    /// live plan untouched.
    pub fn extend_hidden_columns(&mut self, additional_units: Vec<Unit>) {
        if additional_units.is_empty() {
            return;
        }
        self.units.extend(additional_units);
        self.slots = self.units.len();
        self.row.resize(self.slots, 0.0);
        let words = validity_word_count(self.slots);
        if words > self.validity.len() {
            self.validity.resize(words, 0);
        }
    }

    /// The projection of selection `selection`, as slot indices.
    ///
    /// # Panics
    ///
    /// When `selection` names no projection the plan was built with.
    pub fn projection(&self, selection: usize) -> &[usize] {
        &self.projections[selection]
    }

    /// The projection count (one per selection the plan was built from).
    pub fn projection_count(&self) -> usize {
        self.projections.len()
    }

    /// Begins a row: zeroes the union row, clears the validity bitset and
    /// stamps the row's timestamp (UTC epoch seconds). Called once per
    /// step, before the producers write.
    pub fn begin_row(&mut self, local_timestamp: i64) {
        self.row.fill(0.0);
        self.validity.fill(0);
        self.local_timestamp = local_timestamp;
    }

    /// The per-slot declared reporting units.
    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// The union row as recorded.
    pub fn row(&self) -> &[f64] {
        &self.row
    }

    /// The current row's timestamp as UTC epoch seconds. The run's UTC
    /// offset is not applied: a local-epoch stamp must not be assumed from
    /// this field (the row's timestamp column carries the offset).
    pub fn local_timestamp(&self) -> i64 {
        self.local_timestamp
    }

    /// Marks a slot produced. The batch builders and metrics feed read this
    /// nullability; a slot no producer writes stays invalid.
    pub fn set_valid(&mut self, slot: usize) {
        mark_validity_bit(&mut self.validity, slot);
    }

    /// Whether a slot was marked produced.
    pub fn valid(&self, slot: usize) -> bool {
        self.validity[slot / u64::BITS as usize] & (1 << (slot % u64::BITS as usize)) != 0
    }

    /// The row and its validity as one writer: the producers' index-write
    /// surface for the step. Every `write` marks the slot produced; a slot
    /// never written stays invalid and reads as null downstream.
    #[must_use]
    pub fn writer(&mut self) -> RowWriter<'_> {
        RowWriter {
            row: &mut self.row,
            units: &self.units,
            validity: &mut self.validity,
        }
    }

    /// Freezes a row plan from per-report projections already resolved
    /// against the union surface: the destinations entry's freeze resolves
    /// every report's selection against the catalogue first, the union of
    /// the resolved columns is the producer surface, and each projection
    /// lists the union slots of one report's columns, in the report's own
    /// column order.
    #[must_use]
    pub fn from_resolved_projections(
        slots: usize,
        units: Vec<Unit>,
        projections: Vec<Vec<usize>>,
    ) -> Self {
        Self {
            slots,
            units,
            row: vec![0.0; slots],
            validity: vec![0; validity_word_count(slots)],
            local_timestamp: 0,
            projections,
        }
    }

    /// Every selection's projection, in selection (report) order.
    #[must_use]
    pub fn projections(&self) -> &[Vec<usize>] {
        &self.projections
    }
}

/// The step's index-write surface over one row plan's row and validity: the
/// writers' `write` marks the slot produced, an unwritten slot stays
/// invalid and reads as null downstream.
pub struct RowWriter<'a> {
    row: &'a mut [f64],
    units: &'a [Unit],
    validity: &'a mut [u64],
}

impl RowWriter<'_> {
    /// Writes a produced value and marks the slot valid. The value is SI
    /// (every run-state value is, from B-14's run-state commit); the
    /// slot's declared reporting unit converts it once here.
    pub fn write(&mut self, slot: usize, value: f64) {
        let unit = self.units.get(slot).copied().unwrap_or(Unit::None);
        self.row[slot] = unit.from_si(value);
        self.mark_valid(slot);
    }

    /// Writes a value the producer has, or leaves the slot invalid when it
    /// has none: the not-applicable cell is null, never a substituted 0.0.
    pub fn write_opt(&mut self, slot: usize, value: Option<f64>) {
        if let Some(value) = value {
            self.write(slot, value);
        }
    }

    /// Accumulates into a summed cell and marks the slot valid (the
    /// zeroed accumulator is the value). The value is SI; the slot's
    /// declared unit converts it once.
    pub fn add(&mut self, slot: usize, value: f64) {
        let unit = self.units.get(slot).copied().unwrap_or(Unit::None);
        self.row[slot] += unit.from_si(value);
        self.mark_valid(slot);
    }

    /// Marks a slot produced without writing it: the summed cells' zeroed
    /// accumulator is the value.
    pub fn mark_valid(&mut self, slot: usize) {
        mark_validity_bit(self.validity, slot);
    }

    /// Whether a slot was marked produced.
    #[must_use]
    pub fn valid(&self, slot: usize) -> bool {
        self.validity[slot / u64::BITS as usize] & (1 << (slot % u64::BITS as usize)) != 0
    }

    /// Whether every slot of the row was marked produced. Masks the final
    /// word to the row's width, so stray padding bits above `row.len()`
    /// never read as an invalid slot. The width-0 row is trivially valid.
    #[must_use]
    pub fn all_valid(&self) -> bool {
        let full_words = self.row.len() / u64::BITS as usize;
        if self.validity[..full_words]
            .iter()
            .any(|&word| word != u64::MAX)
        {
            return false;
        }
        let tail_bits = self.row.len() % u64::BITS as usize;
        if tail_bits == 0 {
            return true;
        }
        let tail_mask = (1u64 << tail_bits) - 1;
        self.validity[full_words] & tail_mask == tail_mask
    }

    /// The row's validity as packed `u64` words, one bit per slot: bit `s`
    /// of word `s / 64` is set when slot `s` was marked produced. The
    /// writer's one hand-off for a report whose projection is the union
    /// row itself, consumed by [`crate::StreamingRecorder::push_row_bits`].
    #[must_use]
    pub fn validity_words(&self) -> &[u64] {
        self.validity
    }

    /// The row as written, for the readers that follow the producers.
    #[must_use]
    pub fn row(&self) -> &[f64] {
        self.row
    }
}

/// The number of `u64` validity words a row of `slots` slots needs.
pub(crate) fn validity_word_count(slots: usize) -> usize {
    slots.div_ceil(u64::BITS as usize)
}

/// Marks `slot` valid in a packed validity word slice: bit `slot % 64` of
/// word `slot / 64`. The one packing convention the row plan's producers and
/// the table feed's Arrow-nullability buffer share.
pub(crate) fn mark_validity_bit(words: &mut [u64], slot: usize) {
    words[slot / u64::BITS as usize] |= 1 << (slot % u64::BITS as usize);
}

/// Resolves one report's selection against the catalogue: the variable
/// names the report records, in the order its columns carry.
///
/// A `Verbosity` selection resolves to every catalogue variable emitted at
/// the tier (the observe gate honoured, as the schema builder honours it);
/// a `Named` selection resolves exactly and case-sensitively against the
/// variables emittable in this build (returning
/// [`RowPlanError::ObserveFeatureRequired`] for observe-only variables when
/// the `observe` feature is disabled, and [`RowPlanError::UnknownNames`] for
/// unrecognized names with nearest suggestions); a `Pattern` selection globs
/// over the emittable catalogue names and errors when it matches nothing.
///
/// # Errors
///
/// [`RowPlanError::UnknownNames`], [`RowPlanError::ObserveFeatureRequired`],
/// and [`RowPlanError::EmptyPattern`].
pub fn resolve_selection(
    selection: &Selection,
    catalogue: &Catalogue,
) -> Result<Vec<String>, RowPlanError> {
    let names: Vec<&str> = catalogue
        .available_variables()
        .into_iter()
        .map(|def| def.name.as_ref())
        .collect();
    match selection {
        Selection::Verbosity(verbosity) => Ok(catalogue
            .variables_at_verbosity(*verbosity)
            .iter()
            .map(|def| def.name.to_string())
            .collect()),
        Selection::Diagnostics => Ok(catalogue
            .diagnostics_variables()
            .iter()
            .map(|def| def.name.to_string())
            .collect()),
        Selection::Named(selected) => {
            if !cfg!(feature = "observe") {
                let gated: Vec<String> = selected
                    .iter()
                    .filter(|name| catalogue.is_observe_only(name))
                    .map(|name| format!("'{name}'"))
                    .collect();
                if !gated.is_empty() {
                    return Err(RowPlanError::ObserveFeatureRequired(gated.join(", ")));
                }
            }
            resolve_named(selected, &names)
                .map(|slots| slots.iter().map(|&s| names[s].to_string()).collect())
        }
        Selection::Pattern(pattern) => {
            let matched: Vec<String> = names
                .iter()
                .filter(|name| glob_match(pattern, name))
                .map(|name| (*name).to_string())
                .collect();
            if matched.is_empty() {
                Err(RowPlanError::EmptyPattern(pattern.clone()))
            } else {
                Ok(matched)
            }
        }
    }
}

/// Resolves a `Named` selection: every name must resolve exactly and
/// case-sensitively; the error lists each unknown name with up to three
/// nearest surface names by edit distance, ties broken by surface order.
fn resolve_named(selected: &[String], names: &[&str]) -> Result<Vec<usize>, RowPlanError> {
    let mut projection = Vec::with_capacity(selected.len());
    let mut unknown: Vec<String> = Vec::new();
    for name in selected {
        match names.iter().position(|candidate| candidate == name) {
            Some(slot) => projection.push(slot),
            None => unknown.push(format_unknown(name, names)),
        }
    }
    if unknown.is_empty() {
        Ok(projection)
    } else {
        Err(RowPlanError::UnknownNames(unknown.join("; ")))
    }
}

/// Formats one unknown name with its up to three nearest catalogue names
/// (edit distance, ties by catalogue order).
fn format_unknown(name: &str, names: &[&str]) -> String {
    let mut nearest: Vec<(usize, &str)> = names
        .iter()
        .map(|candidate| (edit_distance(name, candidate), *candidate))
        .collect();
    nearest.sort();
    let suggestions: Vec<String> = nearest
        .iter()
        .take(3)
        .map(|(_, candidate)| format!("'{candidate}'"))
        .collect();
    format!("'{name}' (nearest: {})", suggestions.join(", "))
}

/// Levenshtein edit distance over single characters, two-row dynamic
/// programming, no allocation beyond the second row.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != *cb);
            current[j + 1] = (previous[j + 1] + 1).min(current[j] + 1).min(substitution);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

/// Glob match over variable names: `*` matches any run of characters
/// (including the empty run), `?` exactly one, everything else is literal
/// (brackets have no special meaning), case-sensitive. Iterative
/// backtracking over the last `*`.
fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_name = 0usize;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            star_name = n;
            p += 1;
        } else if let Some(star_p) = star {
            star_name += 1;
            n = star_name;
            p = star_p + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::datatypes::{DataType, Field};

    /// A surface over the level-0 and verbosity-2 columns of a small
    /// schema, for the selection-resolution tests.
    fn test_surface() -> SchemaSurface {
        let schema = Schema::new(vec![
            Field::new("Time", DataType::Utf8, false),
            Field::new("Total Electric Power (kW)", DataType::Float64, true),
            Field::new("Total Gas Power (therms/hour)", DataType::Float64, true),
            Field::new("Outdoor Dry Bulb (C)", DataType::Float64, true),
            Field::new("Temperature - Indoor (C)", DataType::Float64, true),
            Field::new("Temperature - Attic (C)", DataType::Float64, true),
        ]);
        SchemaSurface::new(&schema)
    }

    #[test]
    fn unknown_selection_name_errors_listing_unknown_names() {
        let surface = test_surface();

        // A mixed selection: the known name resolves, the unknown one is
        // named by the error.
        let err = RowPlan::build(
            &[
                Selection::Named(vec![
                    "Total Electric Power (kW)".to_string(),
                    "Nope".to_string(),
                ]),
                Selection::Verbosity(2),
            ],
            &surface,
        )
        .expect_err("an unknown name must fail the plan");
        assert!(
            err.to_string().contains("Nope"),
            "the error must name the unknown variable, got: {err}"
        );

        // A case-typo'd name is unknown (resolution is case-sensitive) and
        // the error's first suggestion is the catalogue name nearest by
        // edit distance.
        let err = RowPlan::build(
            &[Selection::Named(vec![
                "Total Electric Power (kw)".to_string(),
            ])],
            &surface,
        )
        .expect_err("a case-typo'd name must fail the plan");
        let message = err.to_string();
        assert!(
            message.contains("'Total Electric Power (kw)'"),
            "the error must name the requested variable, got: {message}"
        );
        let first_suggestion = message
            .split("(nearest: ")
            .nth(1)
            .and_then(|rest| rest.split('\'').nth(1));
        assert_eq!(
            first_suggestion,
            Some("Total Electric Power (kW)"),
            "the first suggestion must be the nearest catalogue name by edit \
             distance, got: {message}"
        );
    }

    #[test]
    fn pattern_matching_nothing_is_an_error() {
        let surface = test_surface();
        let err = RowPlan::build(
            &[Selection::Pattern("no such variable *".to_string())],
            &surface,
        )
        .expect_err("a pattern matching nothing must fail the plan");
        assert!(
            matches!(&err, RowPlanError::EmptyPattern(pattern) if pattern == "no such variable *"),
            "got: {err:?}"
        );
    }

    #[test]
    fn pattern_glob_semantics() {
        let surface = test_surface();
        let build = |pattern: &str| {
            RowPlan::build(&[Selection::Pattern(pattern.to_string())], &surface)
                .map(|plan| plan.projection(0).to_vec())
        };

        // `*` matches every variable.
        assert_eq!(
            build("*").expect("star matches"),
            (0..5).collect::<Vec<usize>>(),
        );
        // A suffix star matches by prefix.
        assert_eq!(
            build("Temperature - *").expect("prefix star matches"),
            vec![3, 4],
        );
        // `?` matches exactly one character.
        assert_eq!(
            build("Temperature - ?ndoor (C)").expect("question mark matches"),
            vec![3],
        );
        // Brackets are literal, not a character class: the pattern matches
        // only a name that carries the brackets.
        assert!(build("Temperature - [I]ndoor (C)").is_err());
        // Case-sensitive: no match for a case-typo'd pattern.
        assert!(build("temperature - *").is_err());
    }

    #[test]
    fn projections_share_the_union_row_and_begin_row_resets_it() {
        let surface = test_surface();
        let plan = RowPlan::build(
            &[
                Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
                Selection::Verbosity(2),
            ],
            &surface,
        )
        .expect("plan builds");
        assert_eq!(plan.slots(), 5);
        assert_eq!(plan.projection_count(), 2);
        // The named projection is the single slot the verbosity projection
        // also carries, at the same position in the union row.
        assert_eq!(plan.projection(0), &[0]);
        assert!(plan.projection(1).contains(&0));

        let mut plan = plan;
        plan.begin_row(1_700_000_000);
        assert_eq!(plan.local_timestamp(), 1_700_000_000);
        assert!(plan.row().iter().all(|&v| v == 0.0));
        assert!(!plan.valid(0));
        plan.writer().write(0, 4.2);
        assert_eq!(plan.row()[0], 4.2);
        assert!(plan.valid(0));
        assert!(!plan.valid(1));
        plan.begin_row(1_700_000_060);
        assert_eq!(plan.row()[0], 0.0);
        assert!(!plan.valid(0));
        assert_eq!(plan.local_timestamp(), 1_700_000_060);
    }

    /// `RowWriter` converts an SI value once through the slot's declared
    /// unit: the base SI `var` slot keeps `3841.8`, the `kVAR` slot scales
    /// it to `3.8418`.
    #[test]
    fn row_writer_scales_si_var_through_the_slot_unit() {
        let mut plan = RowPlan::from_resolved_projections(
            2,
            vec![Unit::VoltAmpereReactive, Unit::KilovoltAmpereReactive],
            vec![vec![0, 1]],
        );
        plan.begin_row(0);
        plan.writer().write(0, 3841.8);
        plan.writer().write(1, 3841.8);
        assert_eq!(plan.row()[0], 3841.8, "the var slot keeps the SI value");
        assert_eq!(plan.row()[1], 3.8418, "the kVAR slot scales the SI value");
    }

    #[test]
    fn edit_distance_orders_suggestions() {
        assert_eq!(edit_distance("kw", "kW"), 1);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("flat", "kart"), 3);
    }

    /// `RowWriter::all_valid` masks the final validity word to the row
    /// width: every real slot set reads valid at every width, including the
    /// widths that straddle a `u64` word boundary, and stray padding bits
    /// above the row are ignored.
    #[test]
    fn all_valid_masks_the_final_word_at_every_width() {
        for slots in [0usize, 1, 63, 64, 65, 100, 127, 128, 129] {
            let mut plan = RowPlan::from_resolved_projections(
                slots,
                vec![Unit::None; slots],
                vec![(0..slots).collect()],
            );
            // An unwritten row is invalid, except the trivially valid
            // width-0 row.
            assert_eq!(
                plan.writer().all_valid(),
                slots == 0,
                "width {slots}: an unwritten row"
            );

            for slot in 0..slots {
                plan.set_valid(slot);
            }
            assert!(
                plan.writer().all_valid(),
                "width {slots}: every real slot valid, padding initially clear"
            );
            // Set every padding bit above the row in the final word; they
            // must not change the answer.
            if slots > 0 {
                plan.validity[slots.div_ceil(u64::BITS as usize) - 1] = u64::MAX;
            }
            assert!(
                plan.writer().all_valid(),
                "width {slots}: every real slot valid, padding ignored"
            );

            if slots > 0 {
                // Clearing the last real slot makes the row invalid even
                // with every padding bit still set.
                let last = slots - 1;
                plan.validity[last / u64::BITS as usize] &= !(1u64 << (last % u64::BITS as usize));
                assert!(
                    !plan.writer().all_valid(),
                    "width {slots}: the last real slot cleared"
                );
            }
        }
    }

    /// `RowWriter::validity_words` hands the packed bitmap across a `u64`
    /// word boundary with one bit per slot.
    #[test]
    fn validity_words_pack_one_bit_per_slot() {
        let mut plan =
            RowPlan::from_resolved_projections(70, vec![Unit::None; 70], vec![Vec::new()]);
        plan.begin_row(0);
        for slot in [0usize, 63, 64, 69] {
            plan.set_valid(slot);
        }
        let writer = plan.writer();
        assert_eq!(
            writer.validity_words(),
            &[1u64 | (1u64 << 63), (1u64 << 0) | (1u64 << 5)][..],
        );
    }

    #[test]
    fn extend_hidden_columns_preserves_the_frozen_prefix_and_appends_write_slots() {
        let mut plan = RowPlan::from_resolved_projections(
            3,
            vec![Unit::Kilowatt, Unit::None, Unit::Celsius],
            vec![vec![0, 2], vec![0, 1, 2]],
        );
        plan.begin_row(123);
        {
            let mut writer = plan.writer();
            writer.write(0, 1_000.0);
            writer.write(1, 2.5);
        }
        let row_before = plan.row().to_vec();
        let valid_before: Vec<bool> = (0..3).map(|slot| plan.valid(slot)).collect();

        plan.extend_hidden_columns(vec![Unit::Kilowatt, Unit::KilogramPerKilogram]);

        assert_eq!(plan.slots(), 5);
        assert_eq!(plan.projection(0), &[0, 2]);
        assert_eq!(plan.projection(1), &[0, 1, 2]);
        assert_eq!(plan.row()[..3], row_before[..]);
        for (slot, &was_valid) in valid_before.iter().enumerate() {
            assert_eq!(plan.valid(slot), was_valid);
        }
        assert!(!plan.valid(3));
        assert!(!plan.valid(4));
        assert_eq!(plan.row()[3], 0.0);
        assert_eq!(plan.row()[4], 0.0);

        {
            let mut writer = plan.writer();
            writer.write(3, 500.0);
            writer.write(4, 0.25);
        }
        assert_eq!(plan.row()[3], 0.5, "the appended slot converts SI once");
        assert_eq!(plan.row()[4], 0.25);
        assert!(plan.valid(3));
        assert!(plan.valid(4));
        for projection in plan.projections() {
            assert!(
                projection.iter().all(|&slot| slot < 3),
                "a report projection stays inside the frozen prefix"
            );
        }
    }

    #[test]
    fn extend_hidden_columns_preserves_validity_across_a_word_boundary() {
        let mut plan =
            RowPlan::from_resolved_projections(64, vec![Unit::None; 64], vec![vec![0, 63]]);
        plan.begin_row(0);
        plan.writer().write(63, 7.0);

        plan.extend_hidden_columns(vec![Unit::None]);

        assert_eq!(plan.slots(), 65);
        assert!(plan.valid(63));
        assert!(!plan.valid(64));
        plan.writer().write(64, 9.0);
        assert!(plan.valid(63));
        assert!(plan.valid(64));
        assert_eq!(plan.row()[63], 7.0);
        assert_eq!(plan.row()[64], 9.0);
    }

    #[test]
    fn resolve_selection_honors_observe_feature_gate() {
        let catalogue = crate::catalogue::build_catalogue(&crate::catalogue::CatalogueInput {
            equipment: Vec::new(),
            zones: Vec::new(),
            zone_metrics: Vec::new(),
            actors: Vec::new(),
            buses: Vec::new(),
            island_components: Vec::new(),
            has_immediate_transfer: false,
            multi_zone: false,
            doorways: Vec::new(),
        })
        .expect("empty dwelling catalogue builds");

        let observe_column = "Natural Ventilation Effective Open Fraction";
        let named = Selection::Named(vec![observe_column.to_string()]);
        let exact_pattern = Selection::Pattern("Natural Ventilation Effective*".to_string());
        let wildcard = Selection::Pattern("*".to_string());

        #[cfg(not(feature = "observe"))]
        {
            let err = resolve_selection(&named, &catalogue)
                .expect_err("observe-only named column must error without the observe feature");
            assert!(
                matches!(&err, RowPlanError::ObserveFeatureRequired(msg) if msg.contains(observe_column)),
                "expected ObserveFeatureRequired naming '{observe_column}', got: {err:?}"
            );

            let err = resolve_selection(&exact_pattern, &catalogue).expect_err(
                "pattern matching only observe-only columns must error without the observe feature",
            );
            assert!(
                matches!(&err, RowPlanError::EmptyPattern(p) if p == "Natural Ventilation Effective*"),
                "got: {err:?}"
            );

            let all = resolve_selection(&wildcard, &catalogue)
                .expect("wildcard pattern resolves available non-observe columns");
            assert!(
                !all.iter().any(|name| name == observe_column),
                "wildcard pattern must exclude observe-only columns in non-observe builds"
            );
            // Every column resolved by `resolve_selection` must survive
            // `build_schema_for_columns` so downstream row-plan freezing never
            // sees a catalogue/schema mismatch.
            let schema = crate::catalogue::build_schema_for_columns(&catalogue, &all);
            assert_eq!(
                schema.fields().len() - 1,
                all.len(),
                "every resolved wildcard column must appear in the built schema"
            );
        }

        #[cfg(feature = "observe")]
        {
            let resolved = resolve_selection(&named, &catalogue)
                .expect("observe-only named column resolves under the observe feature");
            assert_eq!(resolved, vec![observe_column.to_string()]);

            let matched = resolve_selection(&exact_pattern, &catalogue)
                .expect("observe-only pattern matches under the observe feature");
            assert!(
                matched.iter().any(|name| name == observe_column),
                "expected '{observe_column}' in matched columns: {matched:?}"
            );

            let all = resolve_selection(&wildcard, &catalogue)
                .expect("wildcard pattern resolves under the observe feature");
            assert!(
                all.iter().any(|name| name == observe_column),
                "wildcard pattern must include observe-only columns under the observe feature"
            );
        }
    }
}
