//! The output variable catalogue, built from typed declarations.
//!
//! Every variable the engine can produce is declared once,
//! typed (`Unit`, `VariableKind`, `Aggregation`, `Sampling`, nullability),
//! and the catalogue merges the declarations: the dwelling-level static
//! table, a static per-capability table for the core-output columns, a
//! static per-zone-template table, each equipment's typed declarations and
//! each actor's. `build_schema` derives the Arrow schema from the catalogue,
//! so a variable the engine produces but nothing declares cannot silently
//! lose its column: the schema pins compare the catalogue-derived schema
//! against the recorded one at every verbosity.
//!
//! The equipment declarations are merged, not discarded: one telemetry key
//! has one declaration across the workspace. Two equipment declaring the
//! same key with different properties contradict each other, and a static
//! telemetry-derived column whose key the equipment declare differently
//! contradicts the declaration; both are assembly errors naming both sides.
//! The `speed_index` enum labels are the exception: stage ladders are
//! instance metadata, and each core `Speed (-)` column carries its own labels.
//! The static tables are corrected to the declarations where they disagree
//! (the declarations are the authority; the tables mirror them).
//!
//! The per-equipment column set is decided by the typed declarations:
//! the descriptors' `end_use` (the rollup and the column families) and
//! the declared telemetry and capabilities, through
//! [`EquipmentColumnFamilies`]. No name classifier runs anywhere in the
//! builder.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use serde::{Deserialize, Serialize};

use hares_types::{
    AcrossHomes, Aggregation, BusId, CoreCapabilities, EndUse, EquipmentId, FuelType, Sampling,
    TelemetryField, Unit, VariableKind, ZoneId,
};

use crate::columns::{
    bus_energized_column, bus_net_active_power_column, bus_net_reactive_power_column,
    bus_switchover_unserved_energy_column, bus_voltage_column, end_use_electric_power_column,
    equipment_reports_gas_power_column, is_reserved_output_column_name,
    island_component_excess_power_column, island_component_unserved_power_column,
};
use crate::metrics::ZoneMetricSpec;
use hares_input::hpxml::EquipmentSpec;
use hares_input::hpxml::equipment::canonical_instance_namer;

/// An error raised while building a [`Catalogue`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogueError {
    /// Two variables share one name.
    #[error("duplicate output variable name '{name}' (sources: {first}, then {second})")]
    DuplicateName {
        /// The colliding variable name.
        name: String,
        /// Where the first declaration came from.
        first: String,
        /// Where the second declaration came from.
        second: String,
    },
    /// An aggregation that contradicts the variable's kind.
    #[error(
        "variable '{name}' declares aggregation {aggregation:?}, which contradicts its kind {kind}"
    )]
    AggregationMismatch {
        /// The variable name.
        name: String,
        /// The declared aggregation.
        aggregation: Aggregation,
        /// The declared kind, as the catalogue sees it.
        kind: String,
    },
    /// Two declarations of one telemetry key disagree on its properties:
    /// two equipment declaring the same channel differently, or a static
    /// telemetry-derived column whose declaration contradicts the merged
    /// declaration of the key it reads. Names both sides.
    #[error("declared channel '{key}' has contradicting declarations: {first}; {second}")]
    DeclarationConflict {
        /// The telemetry key both declarations describe.
        key: String,
        /// The first declaration's source and properties.
        first: String,
        /// The second declaration's source and properties.
        second: String,
    },
    /// A catalogue built from no variables at all.
    #[error("a catalogue must carry variables: the definitions list is empty")]
    NoVariables,
    /// A host-equipment declared telemetry column whose generated name
    /// collides with a reserved aggregate column name. Emitted columns
    /// must never take over the aggregate namespace, so the catalogue
    /// refuses rather than silently skipping the column.
    #[error(
        "host-equipment telemetry column '{name}' from {origin} collides with a reserved output column name"
    )]
    ReservedName {
        /// The generated column name that collided.
        name: String,
        /// The declaring equipment's source tag.
        origin: String,
    },
}

/// Where a catalogue variable comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VariableSource {
    /// A dwelling-level column (totals, context, envelope gains, setpoints).
    Dwelling,
    /// A per-zone column for the zone with this id.
    Zone(ZoneId),
    /// A per-zone column belonging to a multi-zone model. The typed marker
    /// survives variable-only JSON so table metrics cannot silently take the
    /// legacy single-zone path when richer zone metadata is absent.
    MultiZone(ZoneId),
    /// A per-equipment column owned by the equipment with this id.
    Equipment(EquipmentId),
    /// An actor column owned by the actor registered under this name.
    Actor(Arc<str>),
}

impl VariableSource {
    /// The lowercase source tag (`dwelling`, `zone:<id>`, `equipment:<id>`,
    /// `actor:<name>`).
    #[must_use]
    pub fn tag(&self) -> String {
        match self {
            Self::Dwelling => "dwelling".to_string(),
            Self::Zone(id) | Self::MultiZone(id) => format!("zone:{}", id.0),
            Self::Equipment(id) => format!("equipment:{}", id.0),
            Self::Actor(name) => format!("actor:{name}"),
        }
    }
}

impl std::fmt::Display for VariableSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.tag())
    }
}

fn kind_tag(kind: &VariableKind) -> String {
    match kind {
        VariableKind::Energy => "energy".to_string(),
        VariableKind::Power => "power".to_string(),
        VariableKind::Temperature => "temperature".to_string(),
        VariableKind::Ratio => "ratio".to_string(),
        VariableKind::State => "state".to_string(),
        VariableKind::Enum { labels } => format!("enum({} labels)", labels.len()),
        VariableKind::Quantity { across_homes } => match across_homes {
            AcrossHomes::Sum => "quantity(sum across homes)".to_string(),
            AcrossHomes::Mean => "quantity(mean across homes)".to_string(),
        },
    }
}

/// One output variable: a column the engine can produce, declared once with
/// its unit, kind, aggregation, sampling, nullability and source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariableDef {
    /// The column name. Borrowed in the static tables, owned for
    /// per-equipment expansions.
    pub name: Cow<'static, str>,
    /// The variable's reporting unit. Serialises as the `Unit` variant
    /// name; the Arrow field metadata and the pinned kind table use
    /// `Unit::symbol()` instead.
    pub unit: Unit,
    /// The variable's kind.
    pub kind: VariableKind,
    /// The over-time aggregation rule.
    pub aggregation: Aggregation,
    /// The sampling rule.
    pub sampling: Sampling,
    /// Whether the variable can be missing (null in the report).
    pub nullable: bool,
    /// Where the variable comes from.
    pub source: VariableSource,
    /// What the variable measures, from the declaring site.
    pub description: Cow<'static, str>,
}

impl VariableDef {
    /// Validates the declaration's internal consistency: the aggregation
    /// must not contradict the kind. `Energy` sums (the energy of the step
    /// accumulates); `Enum` takes `Mode`; `State` averages (a duty
    /// fraction); `Last` is legal only for a `Quantity` (a running total's
    /// value at period end).
    pub fn validate(&self) -> Result<(), CatalogueError> {
        use VariableKind as K;
        let kind = kind_tag(&self.kind);
        let ok = matches!(
            (&self.kind, self.aggregation),
            (K::Energy, Aggregation::Sum)
                | (K::Enum { .. }, Aggregation::Mode)
                | (K::State, Aggregation::Mean)
                | (
                    K::Quantity { .. },
                    Aggregation::Sum | Aggregation::Mean | Aggregation::Last
                )
                | (K::Power, Aggregation::Mean)
                | (K::Temperature, Aggregation::Mean)
                | (K::Ratio, Aggregation::Mean)
        );
        if ok {
            Ok(())
        } else {
            Err(CatalogueError::AggregationMismatch {
                name: self.name.to_string(),
                aggregation: self.aggregation,
                kind,
            })
        }
    }
}

/// The per-equipment column families, decided once per instance from the
/// typed declarations: the descriptor's end use, its core-output
/// capabilities and its declared telemetry, never the equipment's name
/// string. Carries the families the catalogue builder and the dwelling's
/// row plan both read, so the schema's emission and the record path's
/// resolution cannot drift.
#[derive(Debug, Clone)]
pub struct EquipmentColumnFamilies {
    /// Whether the equipment burns a combustion fuel (either as its primary
    /// fuel or via declared [`CoreCapabilities::FUEL`], such as dual-fuel
    /// backup combustion) and reports a gas power column.
    pub has_gas: bool,
    /// Whether the typed end use carries the HVAC-or-water-heating column
    /// family (setpoint, capacity, COP, speed, fan, main power, runtime
    /// fraction, the HVAC telemetry blocks). A pool or spa heater's end
    /// use is not in the family; an `Ideal HVAC`'s is.
    pub is_hvac: bool,
    /// Whether the typed end use carries the cooling column family (SHR,
    /// latent gains).
    pub is_cooling: bool,
    /// Whether the equipment declares the heat-pump-heater family's
    /// defining channel (the pan heater power) within the HVAC heating
    /// end use.
    pub is_hp_heater: bool,
    /// Whether the equipment declares a state of charge.
    pub has_soc: bool,
    /// Whether the typed end use is PV.
    pub is_pv: bool,
    /// Whether the typed end use is EV.
    pub is_ev: bool,
    /// The typed end use the rollup groups by.
    pub end_use: EndUse,
}

/// The telemetry key whose declaration defines the heat-pump-heater
/// column family: every heat pump heater declares the pan heater power,
/// and no other heating equipment does.
const HP_HEATER_FAMILY_KEY: &str = "pan_heater_kw";

impl EquipmentColumnFamilies {
    /// The families of one typed descriptor: the end use, capabilities
    /// and declared telemetry the equipment declares.
    #[must_use]
    pub fn of_descriptor(descriptor: &hares_types::EquipmentDescriptor) -> Self {
        Self::of_input(
            &descriptor.end_use,
            descriptor.fuel,
            &descriptor.telemetry_fields,
            descriptor.core_capabilities,
        )
    }

    /// The families of one catalogue input entry.
    #[must_use]
    pub fn of_input(
        end_use: &EndUse,
        fuel: FuelType,
        telemetry: &[TelemetryField],
        core_capabilities: hares_types::CoreCapabilities,
    ) -> Self {
        Self {
            has_gas: equipment_reports_gas_power_column(fuel, core_capabilities),
            is_hvac: end_use.is_hvac_or_water_heating(),
            is_cooling: end_use.is_cooling_family(),
            is_hp_heater: *end_use == EndUse::HVAC_HEATING
                && telemetry
                    .iter()
                    .any(|field| field.name.as_ref() == HP_HEATER_FAMILY_KEY),
            has_soc: core_capabilities.contains(hares_types::CoreCapabilities::HAS_SOC),
            is_pv: *end_use == EndUse::PV,
            is_ev: *end_use == EndUse::EV,
            end_use: end_use.clone(),
        }
    }
}

/// One equipment's catalogue input: its base name (the descriptor's name,
/// numbered into an instance name when it repeats), its typed end use and
/// capabilities, fuel, id and typed telemetry declarations.
#[derive(Debug, Clone)]
pub struct CatalogueEquipment {
    /// The equipment's base name (`"Battery"`; the builder numbers
    /// repeats).
    pub name: String,
    /// The spec-level instance name (`"PV #1"`), which overrides the
    /// numbering when present.
    pub instance_name: Option<String>,
    /// The equipment's id.
    pub id: EquipmentId,
    /// The equipment's fuel.
    pub fuel: FuelType,
    /// The equipment's typed end use: what the rollup groups by and what
    /// decides the column families. The descriptor's own `end_use`.
    pub end_use: EndUse,
    /// The end uses this equipment declares for the aggregate rollup, in
    /// declaration order. A dual-mode HVAC unit declares both heating and
    /// cooling; a single-end-use unit declares its descriptor end use. An
    /// empty list falls back to the descriptor's single end use.
    pub declared_end_uses: Vec<EndUse>,
    /// Whether the equipment is a dual-mode HVAC unit serving both heating
    /// and cooling end uses. Gates the per-zone multi-head columns.
    pub is_dual_mode_hvac: bool,
    /// The equipment's declared core-output capabilities (the SOC
    /// column's family gate).
    pub core_capabilities: CoreCapabilities,
    /// The equipment's typed telemetry declarations
    /// (`descriptor().telemetry_fields`).
    pub telemetry: Vec<TelemetryField>,
    /// Whether the equipment integrates a DC-coupled PV array behind its own
    /// AC inverter. A hybrid battery owns the PV end-use aggregate for its
    /// array, so the catalogue emits `"PV End Use Electric Power (kW)"` for
    /// a hybrid-only home that carries no standalone PV equipment.
    pub has_integrated_dc_pv: bool,
    /// Whether the equipment publishes its declared `TelemetryField`s as
    /// per-instance output columns (`equipment:{instance}:{field}`) at
    /// every verbosity. Read from
    /// [`hares_equipment::Equipment::publishes_declared_telemetry_columns`];
    /// `false` for every built-in equipment, so no built-in schema changes.
    pub publishes_declared_telemetry_columns: bool,
}

impl CatalogueEquipment {
    /// The declared end uses this equipment contributes to the aggregate
    /// rollup. An empty declaration falls back to the descriptor's single
    /// end use so legacy spec-shaped inputs keep one aggregate channel.
    fn declared_end_uses_or_primary(&self) -> &[EndUse] {
        if self.declared_end_uses.is_empty() {
            std::slice::from_ref(&self.end_use)
        } else {
            &self.declared_end_uses
        }
    }
}

/// One actor's catalogue input: its registered name and typed declarations.
#[derive(Debug, Clone)]
pub struct CatalogueActor {
    /// The registered name (`Actor::name()`).
    pub name: Arc<str>,
    /// The actor's typed declarations (`Actor::output_variables()`).
    pub output_variables: Vec<TelemetryField>,
}

/// Everything the catalogue is built from, in equipment and zone order.
#[derive(Debug, Clone, Default)]
pub struct CatalogueInput {
    /// The equipment, in roster order.
    pub equipment: Vec<CatalogueEquipment>,
    /// The zones, in schema order (`(id, display name)`, Indoor included).
    pub zones: Vec<(ZoneId, String)>,
    /// Roster-frozen conditioning, floor-area, HVAC-service and setpoint-axis
    /// metadata for table-based multi-zone metrics. Empty on single-zone models.
    pub zone_metrics: Vec<ZoneMetricSpec>,
    /// The actors, in registration order.
    pub actors: Vec<CatalogueActor>,
    /// The dwelling's declared electrical buses, main bus first then each
    /// non-main bus ascending. The per-bus columns are emitted only when
    /// this lists a sub-bus or `has_immediate_transfer` is set.
    pub buses: Vec<BusId>,
    /// The dwelling's canonical island components, ascending by root bus id
    /// and always starting with the main bus. The per-component imbalance
    /// columns are emitted only when this lists more than one, so a
    /// single-component dwelling's aggregate imbalance is not duplicated per
    /// component. Named by root bus id so the columns stay stable across
    /// roster changes.
    pub island_components: Vec<BusId>,
    /// Whether any source declares an `Immediate` island transfer, so a
    /// single-bus dwelling with an immediate transfer emits its main bus's
    /// switchover-energy column.
    pub has_immediate_transfer: bool,
    /// Whether the dwelling takes the multi-zone output surface: per-zone
    /// telemetry for every modelled zone, per-zone setpoints and envelope
    /// gains, inter-zone heat, and per-connection doorway flows. False keeps
    /// the legacy single-zone schema byte-identical.
    pub multi_zone: bool,
    /// Configured doorway connection identifiers, in deterministic order, for
    /// per-connection flow columns on multi-zone models.
    pub doorways: Vec<String>,
}

/// The catalogue of every output variable a built model can produce.
///
/// Variables are held in schema order (the order the schema blocks emit
/// in), so the Arrow schema at any verbosity is the catalogue filtered to
/// the variables' minimum verbosity, preserving order.
#[derive(Debug, Clone, Default)]
pub struct Catalogue {
    defs: Vec<VariableDef>,
    /// The schema-derivation tags per def.
    tags: Vec<VarTag>,
    index: HashMap<String, usize>,
    /// Column name → the telemetry key the column's value is read from at
    /// record time, for the per-equipment telemetry-derived columns only.
    /// Static-table columns carry a borrowed key; host-equipment declared
    /// columns carry their declared field name, owned per instance.
    telemetry_keys: HashMap<String, Cow<'static, str>>,
    /// The instance-qualified equipment names the catalogue was built from,
    /// in order; the schema metadata derivation (the lighting-created
    /// flags) reads them.
    equipment_names: Vec<String>,
    /// The instance-qualified equipment names paired with their typed end
    /// uses, in the same order. The metrics' primary end-use view, preserved
    /// for compatibility.
    equipment_end_uses: Vec<(String, EndUse)>,
    /// The instance-qualified equipment names paired with every end use each
    /// equipment declares, in equipment order and declaration order with
    /// duplicates removed per equipment. The metrics' end-use equipment gate
    /// and per-end-use equipment counts read this so a dual-mode HVAC unit
    /// counts under both heating and cooling.
    equipment_declared_end_uses: Vec<(String, EndUse)>,
    /// Whether this catalogue describes a multi-zone model.
    multi_zone: bool,
    /// Roster-frozen zone metadata shared with the table metrics feed.
    zone_metrics: Vec<ZoneMetricSpec>,
}

impl Catalogue {
    /// Every variable, in schema order.
    #[must_use]
    pub fn variables(&self) -> &[VariableDef] {
        &self.defs
    }

    /// Resolves a variable by column name.
    #[must_use]
    pub fn resolve(&self, name: &str) -> Option<&VariableDef> {
        self.index.get(name).map(|&i| &self.defs[i])
    }

    /// The telemetry key the named column's value is read from at record
    /// time, for the per-equipment telemetry-derived columns. The core
    /// output, dwelling, zone and actor columns read no telemetry key.
    #[must_use]
    pub fn telemetry_key(&self, column: &str) -> Option<&str> {
        self.telemetry_keys.get(column).map(Cow::as_ref)
    }

    /// The instance-qualified equipment names the catalogue was built from.
    #[must_use]
    pub fn equipment_names(&self) -> &[String] {
        &self.equipment_names
    }

    /// The instance-qualified equipment names paired with their primary
    /// typed end uses, in roster order. This one-entry-per-equipment view is
    /// retained for compatibility; metrics reads
    /// [`Self::equipment_declared_end_uses`] so dual-mode equipment is
    /// classified under every end use it declares.
    #[must_use]
    pub fn equipment_end_uses(&self) -> &[(String, EndUse)] {
        &self.equipment_end_uses
    }

    /// The instance-qualified equipment names paired with every end use each
    /// equipment declares, deduplicated per equipment. A dual-mode HVAC unit
    /// appears under both its heating and cooling end uses.
    #[must_use]
    pub fn equipment_declared_end_uses(&self) -> &[(String, EndUse)] {
        &self.equipment_declared_end_uses
    }

    /// Whether this catalogue describes a multi-zone model.
    #[must_use]
    pub fn is_multi_zone(&self) -> bool {
        self.multi_zone
    }

    /// Roster-frozen conditioning, floor-area, HVAC-service and setpoint-axis
    /// metadata for table-based multi-zone metrics.
    #[must_use]
    pub fn zone_metric_specs(&self) -> &[ZoneMetricSpec] {
        &self.zone_metrics
    }

    /// Builds a catalogue from explicit variable definitions, in order:
    /// the shape `to_json` round trips. The schema-derivation tags default
    /// (every variable at minimum verbosity 0, none observe-only, none
    /// diagnostics) and no column reads a telemetry key: the definitions
    /// carry the catalogue's variables alone. The typed multi-zone source
    /// marker round trips, but richer zone conditioning, floor-area, HVAC and
    /// setpoint-axis metadata does not; table metrics rejects a rebuilt multi-zone
    /// catalogue rather than silently using the legacy summary. Every
    /// definition is validated (`AggregationMismatch` for an aggregation
    /// that contradicts its kind) and an empty definitions list is refused
    /// (a catalogue must carry variables). A duplicate name is an error
    /// naming both sources.
    pub fn from_defs(defs: Vec<VariableDef>) -> Result<Self, CatalogueError> {
        if defs.is_empty() {
            return Err(CatalogueError::NoVariables);
        }
        for def in &defs {
            def.validate()?;
        }
        let mut index: HashMap<String, usize> = HashMap::with_capacity(defs.len());
        for (i, def) in defs.iter().enumerate() {
            let name = def.name.to_string();
            if let Some(&first) = index.get(&name) {
                return Err(CatalogueError::DuplicateName {
                    name,
                    first: defs[first].source.tag(),
                    second: def.source.tag(),
                });
            }
            index.insert(name, i);
        }
        let multi_zone = defs
            .iter()
            .any(|def| matches!(def.source, VariableSource::MultiZone(_)));
        let tags = vec![
            VarTag {
                min_verbosity: 0,
                observe_only: false,
                diagnostics: false,
            };
            defs.len()
        ];
        Ok(Self {
            defs,
            tags,
            index,
            telemetry_keys: HashMap::new(),
            equipment_names: Vec::new(),
            equipment_end_uses: Vec::new(),
            equipment_declared_end_uses: Vec::new(),
            multi_zone,
            zone_metrics: Vec::new(),
        })
    }

    /// The number of variables.
    #[must_use]
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// Whether the catalogue is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// Whether `name` is present in the catalogue and emittable under the
    /// active build features (observe-only columns require the `observe`
    /// feature).
    #[must_use]
    pub fn is_available(&self, name: &str) -> bool {
        self.tag(name)
            .is_some_and(|(_, observe_only)| !observe_only || cfg!(feature = "observe"))
    }

    /// Whether `name` is declared in the catalogue as an observe-only column
    /// (emittable only when compiled with the `observe` feature).
    #[must_use]
    pub fn is_observe_only(&self, name: &str) -> bool {
        self.tag(name).is_some_and(|(_, observe_only)| observe_only)
    }

    /// Every variable emittable under the active build features, in schema
    /// order.
    #[must_use]
    pub fn available_variables(&self) -> Vec<&VariableDef> {
        self.defs
            .iter()
            .zip(&self.tags)
            .filter(|(_, tag)| !tag.observe_only || cfg!(feature = "observe"))
            .map(|(def, _)| def)
            .collect()
    }

    /// The variables emitted at `verbosity`, in schema order, honouring the
    /// `observe` feature gate. The diagnostics variables are not a
    /// verbosity tier: they are selected by the diagnostics request alone.
    #[must_use]
    pub fn variables_at_verbosity(&self, verbosity: u8) -> Vec<&VariableDef> {
        let mut selected = Vec::new();
        for i in 0..self.defs.len() {
            let tag = &self.tags[i];
            if tag.diagnostics {
                continue;
            }
            if tag.min_verbosity <= verbosity && (!tag.observe_only || cfg!(feature = "observe")) {
                selected.push(&self.defs[i]);
            }
        }
        selected
    }

    /// The variable's `(min verbosity, observe-only)` tag, resolved by
    /// column name.
    #[must_use]
    pub fn tag(&self, name: &str) -> Option<(u8, bool)> {
        self.index
            .get(name)
            .map(|&i| (self.tags[i].min_verbosity, self.tags[i].observe_only))
    }

    /// The diagnostics variables, in schema order (the block appends last,
    /// after the actor columns).
    #[must_use]
    pub fn diagnostics_variables(&self) -> &[VariableDef] {
        let start = self.diagnostics_offset().unwrap_or(self.defs.len());
        &self.defs[start..]
    }

    /// The catalogue index of the first diagnostics variable, or `None`
    /// when the model declares none. The diagnostics block is a contiguous
    /// suffix of the schema's variable list.
    #[must_use]
    pub fn diagnostics_offset(&self) -> Option<usize> {
        self.tags.iter().position(|tag| tag.diagnostics)
    }

    /// The catalogue's digest: the hex SHA-256 of the catalogue's
    /// canonical encoding.
    ///
    /// The canonical encoding is the ASCII header `hares-catalogue-v1`
    /// followed by a newline, then one record per variable in schema
    /// order. A record is the variable's fields, each preceded by the NUL
    /// byte, terminated with a newline: the column name; the kind
    /// (`energy`, `power`, `temperature`, `ratio`, `state`, `enum:` with
    /// the labels joined by the ASCII unit separator, or `quantity:` with
    /// the across-homes rule); the over-time aggregation (`sum`, `mean`,
    /// `mode`, `last`); the sampling rule (`interval-mean`,
    /// `instant-at-start`, `instant-at-end`, `interval-total`); the unit's
    /// symbol; and the
    /// nullability (`0` never null, `1` nullable). Every semantic field
    /// the catalogue declares is covered; the prose `description` and the
    /// `source` tag are not, so a digest names the variables a schema
    /// reports, not the sites that declared them.
    #[must_use]
    pub fn digest(&self) -> String {
        use sha2::Digest as _;

        const KIND_SEPARATOR: char = '\u{1f}';
        let mut bytes = Vec::with_capacity(64 + self.defs.len() * 48);
        bytes.extend_from_slice(b"hares-catalogue-v1\n");
        for var in &self.defs {
            bytes.push(0);
            bytes.extend_from_slice(var.name.as_bytes());
            bytes.push(0);
            match &var.kind {
                VariableKind::Energy => bytes.extend_from_slice(b"energy"),
                VariableKind::Power => bytes.extend_from_slice(b"power"),
                VariableKind::Temperature => bytes.extend_from_slice(b"temperature"),
                VariableKind::Ratio => bytes.extend_from_slice(b"ratio"),
                VariableKind::State => bytes.extend_from_slice(b"state"),
                VariableKind::Enum { labels } => {
                    bytes.extend_from_slice(b"enum:");
                    for i in 0..labels.len() {
                        if i > 0 {
                            bytes.extend_from_slice(KIND_SEPARATOR.to_string().as_bytes());
                        }
                        bytes.extend_from_slice(labels.get(i).unwrap_or_default().as_bytes());
                    }
                }
                VariableKind::Quantity { across_homes } => match across_homes {
                    AcrossHomes::Sum => bytes.extend_from_slice(b"quantity:sum"),
                    AcrossHomes::Mean => bytes.extend_from_slice(b"quantity:mean"),
                },
            }
            bytes.push(0);
            bytes.extend_from_slice(
                match var.aggregation {
                    Aggregation::Sum => "sum",
                    Aggregation::Mean => "mean",
                    Aggregation::Mode => "mode",
                    Aggregation::Last => "last",
                }
                .as_bytes(),
            );
            bytes.push(0);
            bytes.extend_from_slice(
                match var.sampling {
                    Sampling::IntervalMean => "interval-mean",
                    Sampling::InstantAtStart => "instant-at-start",
                    Sampling::InstantAtEnd => "instant-at-end",
                    Sampling::IntervalTotal => "interval-total",
                }
                .as_bytes(),
            );
            bytes.push(0);
            bytes.extend_from_slice(var.unit.symbol().as_bytes());
            bytes.push(0);
            bytes.push(if var.nullable { b'1' } else { b'0' });
            bytes.push(b'\n');
        }
        let mut hasher = sha2::Sha256::default();
        hasher.update(&bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Builds the catalogue: the dwelling statics, the per-equipment columns in
/// schema-block order, the per-zone columns, and the actor columns.
///
/// A duplicate name, or an aggregation that contradicts its kind, is an
/// assembly error.
#[allow(clippy::too_many_lines)]
pub fn build_catalogue(input: &CatalogueInput) -> Result<Catalogue, CatalogueError> {
    let mut defs: Vec<VariableDef> = Vec::new();
    let mut tags: Vec<VarTag> = Vec::new();
    let mut telemetry_keys: HashMap<String, Cow<'static, str>> = HashMap::new();

    // The merged declaration table: one telemetry key, one declaration. Two
    // equipment declaring the same key with different properties contradict
    // each other: an assembly error naming both. Host equipment's declared
    // fields are namespaced per instance (`equipment:{instance}:{field}`),
    // not workspace-global keys, so they do not enter this table; the
    // per-instance columns carry their own declaration verbatim.
    let mut declared: HashMap<&str, (String, &TelemetryField)> = HashMap::new();
    for eq in &input.equipment {
        if eq.publishes_declared_telemetry_columns {
            continue;
        }
        let tag = equipment_tag(eq);
        for field in &eq.telemetry {
            match declared.get(field.name.as_ref()) {
                Some((first_tag, first)) if fields_contradict(first, field) => {
                    return Err(CatalogueError::DeclarationConflict {
                        key: field.name.to_string(),
                        first: format!("{first_tag} declares {}", field_summary(first)),
                        second: format!("{tag} declares {}", field_summary(field)),
                    });
                }
                _ => {
                    declared.insert(field.name.as_ref(), (tag.clone(), field));
                }
            }
        }
    }

    // Instance-qualified names, deduplicated and reserved-filtered, exactly
    // as the pre-catalogue build_schema computed them.
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for eq in &input.equipment {
        *counts.entry(eq.name.as_str()).or_insert(0) += 1;
    }
    let mut indices: HashMap<&str, usize> = HashMap::new();
    let instances: Vec<(&CatalogueEquipment, String)> = input
        .equipment
        .iter()
        .map(|eq| {
            let name = if let Some(instance) = &eq.instance_name {
                instance.clone()
            } else if counts[eq.name.as_str()] > 1 {
                let idx = indices.entry(eq.name.as_str()).or_insert(0);
                *idx += 1;
                canonical_instance_namer(eq.name.as_str(), *idx)
            } else {
                eq.name.clone()
            };
            (eq, name)
        })
        .collect();

    // ── Block: verbosity 0 — totals and always-present context ─────────────
    push_statics(&mut defs, &mut tags, 0)?;

    // ── Conditional: per-bus and per-island-component electrical columns ───
    // Emitted only for a multi-bus or Immediate dwelling, so a legacy
    // single-bus StepLag dwelling's schema and catalogue digest are
    // byte-identical. The per-component columns are emitted only when the
    // topology declares more than one component, so a single-bus dwelling's
    // aggregate imbalance is not duplicated per component.
    fn dwelling_def(
        name: String,
        unit: Unit,
        kind: VariableKind,
        aggregation: Aggregation,
        sampling: Sampling,
        description: &'static str,
    ) -> VariableDef {
        VariableDef {
            name: Cow::Owned(name),
            unit,
            kind,
            aggregation,
            sampling,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(description),
        }
    }
    if input.buses.len() > 1 || input.has_immediate_transfer {
        type BusColumnName = fn(BusId) -> String;
        let specs: [(
            BusColumnName,
            Unit,
            VariableKind,
            Aggregation,
            Sampling,
            &str,
        ); 5] = [
            (
                bus_net_active_power_column,
                Unit::Kilowatt,
                VariableKind::Power,
                Aggregation::Mean,
                Sampling::IntervalMean,
                "Net active power on the bus",
            ),
            (
                bus_net_reactive_power_column,
                Unit::KilovoltAmpereReactive,
                VariableKind::Power,
                Aggregation::Mean,
                Sampling::IntervalMean,
                "Net reactive power on the bus",
            ),
            (
                bus_voltage_column,
                Unit::None,
                VariableKind::Ratio,
                Aggregation::Mean,
                Sampling::InstantAtEnd,
                "Bus voltage",
            ),
            (
                bus_energized_column,
                Unit::Boolean,
                VariableKind::State,
                Aggregation::Mean,
                Sampling::InstantAtEnd,
                "Whether the bus is energized",
            ),
            (
                bus_switchover_unserved_energy_column,
                Unit::Joule,
                VariableKind::Energy,
                Aggregation::Sum,
                Sampling::IntervalTotal,
                "Active energy loads could not consume because an immediate island transfer \
                 energized the bus for only part of the step",
            ),
        ];
        for &bus in &input.buses {
            for (name, unit, kind, aggregation, sampling, description) in &specs {
                push_traced(
                    &mut defs,
                    &mut tags,
                    dwelling_def(
                        name(bus),
                        *unit,
                        kind.clone(),
                        *aggregation,
                        *sampling,
                        description,
                    ),
                    0,
                    false,
                )?;
            }
        }
    }
    if input.island_components.len() > 1 {
        type ComponentColumnName = fn(BusId) -> String;
        let specs: [(ComponentColumnName, &str); 2] = [
            (
                island_component_unserved_power_column,
                "Load the island component failed to cover",
            ),
            (
                island_component_excess_power_column,
                "Surplus generation the island component could not absorb",
            ),
        ];
        for &component in &input.island_components {
            for (name, description) in &specs {
                push_traced(
                    &mut defs,
                    &mut tags,
                    dwelling_def(
                        name(component),
                        Unit::Watt,
                        VariableKind::Power,
                        Aggregation::Mean,
                        Sampling::IntervalMean,
                        description,
                    ),
                    0,
                    false,
                )?;
            }
        }
    }

    // ── Block: verbosity 1 — per-equipment power ───────────────────────────
    for (eq, name) in &instances {
        let families = EquipmentColumnFamilies::of_input(
            &eq.end_use,
            eq.fuel,
            &eq.telemetry,
            eq.core_capabilities,
        );
        let member = format!("{name} {ELECTRIC_SUFFIX}");
        if is_reserved_output_column_name(&member) {
            continue;
        }
        push_traced(
            &mut defs,
            &mut tags,
            variable_for(CORE_OUTPUT_VARIABLES[0].1.clone(), &member, eq.id),
            1,
            false,
        )?;
        if families.has_gas {
            push_traced(
                &mut defs,
                &mut tags,
                variable_for(
                    CORE_OUTPUT_VARIABLES[1].1.clone(),
                    &format!("{name} {GAS_SUFFIX}"),
                    eq.id,
                ),
                1,
                false,
            )?;
        }
    }

    // Per-end-use aggregates: one column per typed end use that has at
    // least one equipment, keyed on the declared end use, in equipment
    // order. The rollup groups by the descriptor's end use, never the
    // name string.
    let mut seen_end_uses: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // The first hybrid battery owns the PV end-use aggregate for its
    // integrated DC array: no standalone PV equipment is on the roster of a
    // hybrid-only home, so the column is emitted from the battery's id.
    let mut hybrid_id: Option<EquipmentId> = None;
    for eq in &input.equipment {
        if eq.has_integrated_dc_pv && hybrid_id.is_none() {
            hybrid_id = Some(eq.id);
        }
        for end_use in eq.declared_end_uses_or_primary() {
            tracing::debug!(
                equipment = %eq.name,
                end_use = %end_use.as_str(),
                "equipment end use at catalogue build"
            );
            if seen_end_uses.insert(end_use.display_name().to_string()) {
                let name = end_use_electric_power_column(end_use);
                push_traced(
                    &mut defs,
                    &mut tags,
                    variable_for(END_USE_AGGREGATE_VARIABLE.clone(), &name, eq.id),
                    1,
                    false,
                )?;
            }
        }
    }
    // A hybrid battery's integrated DC array produces the PV end-use
    // aggregate even though no standalone PV equipment carries it, so a
    // hybrid-only home still reports its utilized solar. A standalone PV
    // already emitted the column above, so the set keeps it single.
    if let Some(id) = hybrid_id {
        let pv = EndUse::PV;
        if seen_end_uses.insert(pv.display_name().to_string()) {
            let name = end_use_electric_power_column(&pv);
            push_traced(
                &mut defs,
                &mut tags,
                variable_for(END_USE_AGGREGATE_VARIABLE.clone(), &name, id),
                1,
                false,
            )?;
        }
    }

    // ── Block: verbosity 2 — per-zone temperatures, unmet load, ground ─────
    for (zone_id, label) in &input.zones {
        if input.multi_zone || label != "Indoor" {
            push_traced(
                &mut defs,
                &mut tags,
                zone_variable(&ZONE_TEMP_TEMPLATE, *zone_id, label, input.multi_zone),
                2,
                false,
            )?;
        }
    }
    if input.multi_zone {
        for (zone_id, label) in &input.zones {
            for template in [&HUMIDITY_RATIO_TEMPLATE, &RELATIVE_HUMIDITY_TEMPLATE] {
                push_traced(
                    &mut defs,
                    &mut tags,
                    zone_variable(template, *zone_id, label, input.multi_zone),
                    2,
                    false,
                )?;
            }
        }
    }
    push_statics(&mut defs, &mut tags, 2)?;

    // ── Block: verbosity 3 — per-equipment state ───────────────────────────
    for (eq, name) in &instances {
        let families = EquipmentColumnFamilies::of_input(
            &eq.end_use,
            eq.fuel,
            &eq.telemetry,
            eq.core_capabilities,
        );
        let member = format!("{name} {ELECTRIC_SUFFIX}");
        if is_reserved_output_column_name(&member) {
            continue;
        }
        push_traced(
            &mut defs,
            &mut tags,
            variable_for(
                CORE_OUTPUT_VARIABLES[2].1.clone(),
                &format!("{name} {MODE_SUFFIX}"),
                eq.id,
            ),
            3,
            false,
        )?;
        if families.is_hvac {
            push_traced(
                &mut defs,
                &mut tags,
                variable_for(
                    CORE_OUTPUT_VARIABLES[3].1.clone(),
                    &format!("{name} {SETPOINT_SUFFIX}"),
                    eq.id,
                ),
                3,
                false,
            )?;
        }
        if families.has_soc {
            push_traced(
                &mut defs,
                &mut tags,
                variable_for(
                    CORE_OUTPUT_VARIABLES[4].1.clone(),
                    &format!("{name} {SOC_SUFFIX}"),
                    eq.id,
                ),
                3,
                false,
            )?;
        }
    }

    // ── Block: verbosity 4 — per-equipment energy, HVAC delivery ───────────
    for (eq, name) in &instances {
        let member = format!("{name} {ELECTRIC_SUFFIX}");
        if is_reserved_output_column_name(&member) {
            continue;
        }
        push_traced(
            &mut defs,
            &mut tags,
            variable_for(
                CORE_OUTPUT_VARIABLES[5].1.clone(),
                &format!("{name} {ENERGY_SUFFIX}"),
                eq.id,
            ),
            4,
            false,
        )?;
    }
    push_statics(&mut defs, &mut tags, 4)?;

    // ── Block: verbosity 5 — reactive power, power factor, gains ───────────
    for (eq, name) in &instances {
        let member = format!("{name} {ELECTRIC_SUFFIX}");
        if is_reserved_output_column_name(&member) {
            continue;
        }
        push_traced(
            &mut defs,
            &mut tags,
            variable_for(
                CORE_OUTPUT_VARIABLES[6].1.clone(),
                &format!("{name} {REACTIVE_SUFFIX}"),
                eq.id,
            ),
            5,
            false,
        )?;
        push_traced(
            &mut defs,
            &mut tags,
            variable_for(
                CORE_OUTPUT_VARIABLES[7].1.clone(),
                &format!("{name} {POWER_FACTOR_SUFFIX}"),
                eq.id,
            ),
            5,
            false,
        )?;
    }
    push_statics(&mut defs, &mut tags, 5)?;

    // ── Block: verbosity 6 — envelope gains and per-zone attribution ───────
    push_statics(&mut defs, &mut tags, 6)?;
    for (zone_id, label) in &input.zones {
        if input.multi_zone || label != "Indoor" {
            push_traced(
                &mut defs,
                &mut tags,
                zone_variable(&INFILTRATION_TEMPLATE, *zone_id, label, input.multi_zone),
                6,
                false,
            )?;
            push_traced(
                &mut defs,
                &mut tags,
                zone_variable(&LWR_TEMPLATE, *zone_id, label, input.multi_zone),
                6,
                false,
            )?;
        }
    }
    for (zone_id, label) in &input.zones {
        push_traced(
            &mut defs,
            &mut tags,
            zone_variable(
                &HEATING_DELIVERED_TEMPLATE,
                *zone_id,
                label,
                input.multi_zone,
            ),
            6,
            false,
        )?;
        push_traced(
            &mut defs,
            &mut tags,
            zone_variable(
                &COOLING_DELIVERED_TEMPLATE,
                *zone_id,
                label,
                input.multi_zone,
            ),
            6,
            false,
        )?;
    }
    if input.multi_zone {
        for (zone_id, label) in &input.zones {
            for template in [
                &WINDOW_SOLAR_TEMPLATE,
                &WALL_HEAT_GAIN_TEMPLATE,
                &FLOOR_HEAT_GAIN_TEMPLATE,
                &ROOF_HEAT_GAIN_TEMPLATE,
                &WINDOW_HEAT_GAIN_TEMPLATE,
                &INTERNAL_MASS_HEAT_GAIN_TEMPLATE,
                &INTERZONE_PARTITION_HEAT_GAIN_TEMPLATE,
                &INTERZONE_SENSIBLE_HEAT_GAIN_TEMPLATE,
                &INTERNAL_GAIN_TEMPLATE,
                &FORCED_VENTILATION_TEMPLATE,
                &NATURAL_VENTILATION_TEMPLATE,
                &RESIDUAL_TEMPLATE,
            ] {
                push_traced(
                    &mut defs,
                    &mut tags,
                    zone_variable(template, *zone_id, label, input.multi_zone),
                    6,
                    false,
                )?;
            }
        }
        for connection_id in &input.doorways {
            let doorway_columns = [
                (
                    " Volume Flow (m3/s)",
                    Unit::CubicMeterPerSecond,
                    VariableKind::Quantity {
                        across_homes: AcrossHomes::Sum,
                    },
                    "Doorway buoyancy one-way volumetric exchange flow",
                ),
                (
                    " Mass Flow (kg/s)",
                    Unit::KilogramPerSecond,
                    VariableKind::Quantity {
                        across_homes: AcrossHomes::Sum,
                    },
                    "Doorway buoyancy dry-air mass exchange flow",
                ),
                (
                    " Sensible Heat Flow (W)",
                    Unit::Watt,
                    VariableKind::Power,
                    "Committed doorway sensible exchange heat flow from from_zone to to_zone",
                ),
                (
                    " Moisture Flow (kg/s)",
                    Unit::KilogramPerSecond,
                    VariableKind::Quantity {
                        across_homes: AcrossHomes::Sum,
                    },
                    "Doorway moisture exchange mass flow from from_zone to to_zone",
                ),
            ];
            for (suffix, unit, kind, description) in doorway_columns {
                let name = format!("Doorway {connection_id}{suffix}");
                let def = VariableDef {
                    name: Cow::Owned(name),
                    unit,
                    kind,
                    aggregation: Aggregation::Mean,
                    sampling: Sampling::IntervalMean,
                    nullable: true,
                    source: VariableSource::Dwelling,
                    description: Cow::Borrowed(description),
                };
                push_traced(&mut defs, &mut tags, def, 6, false)?;
            }
        }
    }

    // ── Block: verbosity 7 — schedule, defrost/ER, HVAC performance ────────
    if input.multi_zone {
        for (zone_id, label) in &input.zones {
            for template in [
                &SCHEDULED_HEATING_SETPOINT_TEMPLATE,
                &SCHEDULED_COOLING_SETPOINT_TEMPLATE,
                &RUNTIME_HEATING_SETPOINT_TEMPLATE,
                &RUNTIME_COOLING_SETPOINT_TEMPLATE,
            ] {
                push_traced(
                    &mut defs,
                    &mut tags,
                    zone_variable(template, *zone_id, label, input.multi_zone),
                    7,
                    false,
                )?;
            }
        }
    }
    for (eq, name) in &instances {
        let families = EquipmentColumnFamilies::of_input(
            &eq.end_use,
            eq.fuel,
            &eq.telemetry,
            eq.core_capabilities,
        );
        let member = format!("{name} {ELECTRIC_SUFFIX}");
        if is_reserved_output_column_name(&member) {
            continue;
        }
        push_traced(
            &mut defs,
            &mut tags,
            variable_for(
                CORE_OUTPUT_VARIABLES[8].1.clone(),
                &format!("{name} {SCHEDULE_SUFFIX}"),
                eq.id,
            ),
            7,
            false,
        )?;
        if families.is_hp_heater {
            for t in HP_HEATER_V7_COLUMNS {
                push_traced(
                    &mut defs,
                    &mut tags,
                    telemetry_variable(t, name, eq, &declared, &mut telemetry_keys)?,
                    7,
                    false,
                )?;
            }
        }
        if families.is_hvac {
            if families.is_cooling {
                for t in COOLING_V7_COLUMNS {
                    push_traced(
                        &mut defs,
                        &mut tags,
                        telemetry_variable(t, name, eq, &declared, &mut telemetry_keys)?,
                        7,
                        false,
                    )?;
                }
            }
            // Speed and Main Power read CoreOutput; Fan Power and Runtime
            // Fraction read telemetry. The interleaving is today's column
            // order (columns.rs's v7 block): speed, main, fan, runtime
            // fraction, capacity, COP.
            let core = |i: usize| {
                let t = &CORE_OUTPUT_VARIABLES[i].1;
                let mut def = variable_for(t.clone(), &format!("{name} {}", t.name), eq.id);
                if i == HVAC_V7_CORE_COLUMNS_START
                    && let Some(speed) = eq
                        .telemetry
                        .iter()
                        .find(|field| field.name == "speed_index")
                    && let (
                        VariableKind::Enum {
                            labels: declared @ hares_types::EnumLabels::Runtime(_),
                        },
                        VariableKind::Enum { labels: output },
                    ) = (&speed.kind, &mut def.kind)
                    && declared.len() > output.len()
                {
                    *output = declared.clone();
                }
                def
            };
            let mut hvac_v7: Vec<VariableDef> = Vec::with_capacity(6);
            hvac_v7.push(core(HVAC_V7_CORE_COLUMNS_START));
            hvac_v7.push(core(HVAC_V7_CORE_COLUMNS_START + 1));
            for t in HVAC_V7_TELEMETRY_COLUMNS {
                hvac_v7.push(telemetry_variable(
                    t,
                    name,
                    eq,
                    &declared,
                    &mut telemetry_keys,
                )?);
            }
            hvac_v7.push(core(HVAC_V7_CORE_COLUMNS_START + 2));
            hvac_v7.push(core(HVAC_V7_CORE_COLUMNS_START + 3));
            for def in hvac_v7 {
                push(&mut defs, &mut tags, def, 7, false)?;
            }
        }
    }
    push_statics(&mut defs, &mut tags, 7)?;

    // ── Block: verbosity 8 — per-equipment telemetry diagnostics ───────────
    for (eq, name) in &instances {
        let families = EquipmentColumnFamilies::of_input(
            &eq.end_use,
            eq.fuel,
            &eq.telemetry,
            eq.core_capabilities,
        );
        let member = format!("{name} {ELECTRIC_SUFFIX}");
        if is_reserved_output_column_name(&member) {
            continue;
        }
        for (applies, table) in [
            (families.is_hvac, &HVAC_V8_COLUMNS),
            (families.is_hp_heater, &HP_HEATER_V8_COLUMNS),
            (families.is_pv, &PV_V8_COLUMNS),
            (families.is_ev, &EV_V8_COLUMNS),
        ] {
            if !applies {
                continue;
            }
            for t in table.iter() {
                push_traced(
                    &mut defs,
                    &mut tags,
                    telemetry_variable(t, name, eq, &declared, &mut telemetry_keys)?,
                    8,
                    false,
                )?;
            }
        }
    }

    // ── Host-equipment declared telemetry columns ─────────────────────────
    // A host-implemented equipment that publishes its declared
    // `TelemetryField`s gets one `equipment:{instance}:{field}` column per
    // declared field, in declared order, present at every verbosity (the
    // actor columns' contract). The column carries the field's own unit,
    // kind, aggregation, sampling, nullability and description, and the
    // owning equipment's id as its source, so the row bindings and the unit
    // enrichment resolve it without a name classifier. Built-in equipment
    // declares through the static tables above, so no built-in schema
    // changes.
    for (eq, name) in &instances {
        if !eq.publishes_declared_telemetry_columns {
            continue;
        }
        for field in &eq.telemetry {
            let col_name = format!("equipment:{name}:{}", field.name);
            if is_reserved_output_column_name(&col_name) {
                return Err(CatalogueError::ReservedName {
                    name: col_name,
                    origin: equipment_tag(eq),
                });
            }
            telemetry_keys.insert(col_name.clone(), field.name.clone());
            push_traced(
                &mut defs,
                &mut tags,
                VariableDef {
                    name: Cow::Owned(col_name),
                    unit: field.unit,
                    kind: field.kind.clone(),
                    aggregation: field.aggregation,
                    sampling: field.sampling,
                    nullable: field.nullable,
                    source: VariableSource::Equipment(eq.id),
                    description: field.description.clone(),
                },
                0,
                false,
            )?;
        }
    }

    // ── Actor columns: appended last, present at every verbosity ───────────
    for actor in &input.actors {
        let mut keys: Vec<&TelemetryField> = actor.output_variables.iter().collect();
        keys.sort_by(|a, b| a.name.as_ref().cmp(b.name.as_ref()));
        for field in keys {
            push_traced(
                &mut defs,
                &mut tags,
                VariableDef {
                    name: Cow::Owned(format!("actor:{}:{}", actor.name, field.name)),
                    unit: field.unit,
                    kind: field.kind.clone(),
                    aggregation: field.aggregation,
                    sampling: field.sampling,
                    nullable: true,
                    source: VariableSource::Actor(actor.name.clone()),
                    description: field.description.clone(),
                },
                0,
                false,
            )?;
        }
    }

    // Block: verbosity 9 - multi-head per-zone HVAC telemetry.
    // Emitted only when the roster carries a dual-mode HVAC unit, so a
    // legacy/single-head catalogue schema stays byte-identical. The minimum
    // verbosity 9 keeps every report preset free of these columns while the
    // metrics union at u8::MAX includes them.
    if input.multi_zone && input.equipment.iter().any(|eq| eq.is_dual_mode_hvac) {
        for (zone_id, label) in &input.zones {
            for (prefix, description) in [
                (
                    "Multi-Head HVAC Electric Power - ",
                    "Multi-head HVAC metered electric power attributed to the zone",
                ),
                (
                    "Multi-Head Unmet Heating - ",
                    "Multi-head HVAC unmet sensible heating demand in the zone",
                ),
                (
                    "Multi-Head Unmet Cooling - ",
                    "Multi-head HVAC unmet sensible cooling demand in the zone",
                ),
            ] {
                let def = VariableDef {
                    name: Cow::Owned(format!("{prefix}{label} (W)")),
                    unit: Unit::Watt,
                    kind: VariableKind::Power,
                    aggregation: Aggregation::Mean,
                    sampling: Sampling::IntervalMean,
                    nullable: true,
                    source: VariableSource::MultiZone(*zone_id),
                    description: Cow::Borrowed(description),
                };
                push_traced(&mut defs, &mut tags, def, 9, false)?;
            }
        }
    }

    // ── The engine's per-step weather channels: in no verbosity preset ─────
    // In the catalogue (a named selection resolves them) with a minimum
    // verbosity no preset reaches, so no preset's schema carries them.
    push_statics(&mut defs, &mut tags, 9)?;

    // ── Diagnostics block: the per-step diagnostics, appended last ────────
    // Never emitted by a verbosity preset; the diagnostics request selects
    // the whole block. The order is the pre-catalogue CSV writer's column
    // order.
    push_diagnostics(&mut defs, &mut tags, DIAGNOSTICS_STEP.clone())?;
    push_diagnostics(&mut defs, &mut tags, DIAGNOSTICS_TIMESTAMP_S.clone())?;
    push_diagnostics(&mut defs, &mut tags, DIAGNOSTICS_OUTDOOR_TEMP_C.clone())?;
    for (zone_id, _label) in &input.zones {
        for def in diagnostics_zone_variables(*zone_id) {
            push_diagnostics(&mut defs, &mut tags, def)?;
        }
    }
    push_diagnostics(&mut defs, &mut tags, DIAGNOSTICS_ELECTRICAL_NET_W.clone())?;
    push_diagnostics(&mut defs, &mut tags, DIAGNOSTICS_ELECTRICAL_NET_VAR.clone())?;
    for def in [
        DIAGNOSTICS_PORT_RADIANT_W.clone(),
        DIAGNOSTICS_PORT_SHORTWAVE_W.clone(),
        DIAGNOSTICS_PORT_CONVECTIVE_W.clone(),
        DIAGNOSTICS_WINDOW_SOLAR_W.clone(),
        DIAGNOSTICS_OPAQUE_SOLAR_LWR_W.clone(),
        DIAGNOSTICS_INTERIOR_LWR_W.clone(),
        DIAGNOSTICS_INTERNAL_GAIN_W.clone(),
        DIAGNOSTICS_AIR_DENSITY.clone(),
        DIAGNOSTICS_GHI.clone(),
    ] {
        push_diagnostics(&mut defs, &mut tags, def)?;
    }

    // A duplicate name is an assembly error naming both sources.
    let mut index: HashMap<String, usize> = HashMap::with_capacity(defs.len());
    for (i, def) in defs.iter().enumerate() {
        let name = def.name.to_string();
        if let Some(&first) = index.get(&name) {
            return Err(CatalogueError::DuplicateName {
                name,
                first: defs[first].source.tag(),
                second: def.source.tag(),
            });
        }
        index.insert(name, i);
    }

    let equipment_names = instances.iter().map(|(_, name)| name.clone()).collect();
    let equipment_end_uses = instances
        .iter()
        .map(|(eq, name)| (name.clone(), eq.end_use.clone()))
        .collect();
    let declared_count: usize = instances
        .iter()
        .map(|(eq, _)| eq.declared_end_uses_or_primary().len())
        .sum();
    let mut equipment_declared_end_uses: Vec<(String, EndUse)> = Vec::with_capacity(declared_count);
    for (eq, name) in &instances {
        let declared = eq.declared_end_uses_or_primary();
        for (position, end_use) in declared.iter().enumerate() {
            if declared[..position].contains(end_use) {
                continue;
            }
            equipment_declared_end_uses.push(((*name).clone(), end_use.clone()));
        }
    }
    Ok(Catalogue {
        defs,
        tags,
        index,
        telemetry_keys,
        equipment_names,
        equipment_end_uses,
        equipment_declared_end_uses,
        multi_zone: input.multi_zone,
        zone_metrics: input.zone_metrics.clone(),
    })
}

/// Validates and appends one variable with its schema-derivation tags.
/// The schema-derivation tags one catalogue variable carries: the minimum
/// verbosity tier that emits it, whether the variable exists only under the
/// `observe` feature gate, and whether it is a diagnostics variable (the
/// diagnostics report's block: never emitted by a verbosity preset,
/// appended to the schema only when the run requests the diagnostics).
#[derive(Debug, Clone, Copy)]
struct VarTag {
    min_verbosity: u8,
    observe_only: bool,
    diagnostics: bool,
}

/// Emits the variable's nullability at catalogue build, at `debug` (B-6):
/// the catalogue decides, per variable, what a missing value means.
fn push_traced(
    defs: &mut Vec<VariableDef>,
    tags: &mut Vec<VarTag>,
    def: VariableDef,
    min_v: u8,
    observe_only: bool,
) -> Result<(), CatalogueError> {
    tracing::debug!(
        variable = %def.name,
        nullability = if def.nullable { "nullable" } else { "not nullable" },
        "output variable nullability"
    );
    push(defs, tags, def, min_v, observe_only)
}

/// The field-metadata marker a diagnostics column carries in the Arrow
/// schema: the diagnostics block is self-describing, so the row plan's
/// freeze resolves the block from the schema alone.
pub const DIAGNOSTICS_METADATA_KEY: &str = "hares_diagnostics";

fn push(
    defs: &mut Vec<VariableDef>,
    tags: &mut Vec<VarTag>,
    def: VariableDef,
    min_v: u8,
    observe_only: bool,
) -> Result<(), CatalogueError> {
    def.validate()?;
    defs.push(def);
    tags.push(VarTag {
        min_verbosity: min_v,
        observe_only,
        diagnostics: false,
    });
    Ok(())
}

/// Appends one diagnostics variable: never in a verbosity preset, tagged
/// for the diagnostics report's schema block.
fn push_diagnostics(
    defs: &mut Vec<VariableDef>,
    tags: &mut Vec<VarTag>,
    def: VariableDef,
) -> Result<(), CatalogueError> {
    def.validate()?;
    defs.push(def);
    tags.push(VarTag {
        min_verbosity: 0,
        observe_only: false,
        diagnostics: true,
    });
    Ok(())
}

/// Pushes the dwelling-level static variables of one verbosity block.
fn push_statics(
    defs: &mut Vec<VariableDef>,
    tags: &mut Vec<VarTag>,
    min_verbosity: u8,
) -> Result<(), CatalogueError> {
    for (_name, def, level, observe_only) in DWELLING_VARIABLES {
        if *level == min_verbosity {
            push(defs, tags, def.clone(), *level, *observe_only)?;
        }
    }
    Ok(())
}

/// Overrides a template's name and source for one equipment instance.
fn variable_for(mut def: VariableDef, name: &str, id: EquipmentId) -> VariableDef {
    def.name = Cow::Owned(name.to_string());
    def.source = VariableSource::Equipment(id);
    def
}

/// The source tag for a catalogue input equipment, naming id and base name.
fn equipment_tag(eq: &CatalogueEquipment) -> String {
    format!("equipment:{} ({})", eq.id.0, eq.name)
}

/// A declaration's semantic properties, for a conflict message. The
/// description is prose and may differ between declaring sites; the unit,
/// kind (with its label table), aggregation, sampling and nullability
/// may not.
fn field_summary(field: &TelemetryField) -> String {
    format!(
        "unit '{}', kind {}, aggregation {:?}, sampling {:?}, nullable {}",
        field.unit.symbol(),
        kind_summary(&field.kind),
        field.aggregation,
        field.sampling,
        field.nullable,
    )
}

fn def_summary(def: &VariableDef) -> String {
    format!(
        "unit '{}', kind {}, aggregation {:?}, sampling {:?}, nullable {}",
        def.unit.symbol(),
        kind_summary(&def.kind),
        def.aggregation,
        def.sampling,
        def.nullable,
    )
}

fn kind_summary(kind: &VariableKind) -> String {
    match kind {
        VariableKind::Enum { labels } => {
            let spellings: Vec<&str> = (0..labels.len())
                .map(|i| labels.get(i).unwrap_or_default())
                .collect();
            format!("enum {spellings:?}")
        }
        other => kind_tag(other),
    }
}

/// Whether two declarations of one telemetry key disagree on any semantic
/// property. Prose (the description) may differ; the unit, kind,
/// aggregation, sampling and nullability may not.
fn fields_contradict(a: &TelemetryField, b: &TelemetryField) -> bool {
    // Speed ladders are instance metadata: two composites can legitimately
    // declare different stage counts. Their per-instance core speed columns
    // carry their own labels, so only a non-enum speed declaration conflicts.
    let kind_conflicts = if a.name == "speed_index" && b.name == "speed_index" {
        !matches!(
            (&a.kind, &b.kind),
            (VariableKind::Enum { .. }, VariableKind::Enum { .. })
        )
    } else {
        a.kind != b.kind
    };
    a.unit != b.unit
        || kind_conflicts
        || a.aggregation != b.aggregation
        || a.sampling != b.sampling
        || a.nullable != b.nullable
}

/// Builds one telemetry-derived column for one equipment instance: the
/// static table's declaration, checked against the declaration of the
/// telemetry key the column reads. Built-ins use the merged declaration;
/// publishing hosts use their own per-instance declaration. A contradiction
/// is an assembly error naming both sides. Records the column's telemetry key
/// for the schema-enrichment check.
fn telemetry_variable(
    t: &TelemetryColumn,
    name: &str,
    eq: &CatalogueEquipment,
    declared: &HashMap<&str, (String, &TelemetryField)>,
    telemetry_keys: &mut HashMap<String, Cow<'static, str>>,
) -> Result<VariableDef, CatalogueError> {
    let def = variable_for(t.def.clone(), &format!("{name} {}", t.suffix), eq.id);
    // Host fields stay out of the cross-equipment declaration table, but a
    // host's static family columns must still agree with its own field.
    let declaration = if eq.publishes_declared_telemetry_columns {
        eq.telemetry
            .iter()
            .find(|field| field.name.as_ref() == t.key)
            .map(|field| (equipment_tag(eq), field))
    } else {
        declared.get(t.key).cloned()
    };
    if let Some((first_tag, field)) = declaration
        && column_field_contradiction(&def, field)
    {
        return Err(CatalogueError::DeclarationConflict {
            key: t.key.to_string(),
            first: format!(
                "the static per-capability column '{}' ({}) declares {}",
                def.name,
                def.source.tag(),
                def_summary(&def)
            ),
            second: format!("{first_tag} declares {}", field_summary(field)),
        });
    }
    telemetry_keys.insert(def.name.to_string(), Cow::Borrowed(t.key));
    Ok(def)
}

/// Whether a column's declaration and the declaration of the telemetry key
/// it reads disagree on any semantic property. Prose (the
/// description) may differ; the unit, kind, aggregation, sampling and
/// nullability may not.
fn column_field_contradiction(def: &VariableDef, field: &TelemetryField) -> bool {
    def.unit != field.unit
        || def.kind != field.kind
        || def.aggregation != field.aggregation
        || def.sampling != field.sampling
        || def.nullable != field.nullable
}

/// Builds a per-zone variable from a zone-template declaration.
fn zone_variable(
    template: &ZoneTemplate,
    zone_id: ZoneId,
    label: &str,
    multi_zone: bool,
) -> VariableDef {
    let mut def = template.def.clone();
    def.name = Cow::Owned(format!("{}{label}{}", template.prefix, template.suffix));
    def.source = if multi_zone {
        VariableSource::MultiZone(zone_id)
    } else {
        VariableSource::Zone(zone_id)
    };
    def
}

/// The timestamp column: the row label, prefixed to every schema. Not a
/// catalogue variable (it is the row's index, not an observable; the row
/// plan that replaces per-step column lookup carries it as the i64 local
/// timestamp).
const TIMESTAMP_COL: &str = "Time";

const ELECTRIC_SUFFIX: &str = "Electric Power (kW)";
const GAS_SUFFIX: &str = "Gas Power (therms/hour)";
const MODE_SUFFIX: &str = "Mode (-)";
const SETPOINT_SUFFIX: &str = "Setpoint (C)";
const SOC_SUFFIX: &str = "SOC (-)";
const ENERGY_SUFFIX: &str = "Energy (kWh)";
const REACTIVE_SUFFIX: &str = "Reactive Power (kVAR)";
const POWER_FACTOR_SUFFIX: &str = "Power Factor (-)";
const SCHEDULE_SUFFIX: &str = "Schedule (-)";

/// The static per-capability table: the per-equipment core-output columns
/// every equipment produces from `CoreOutput`/`CoreCapabilities`, as
/// `(suffix, def)` pairs. The per-equipment `Mode (-)` column's labels are
/// `EnumLabels::Static`, so the table compiles as a `static`. The table's
/// order is the family order build_catalogue expands it in.
#[allow(clippy::type_complexity)]
static CORE_OUTPUT_VARIABLES: &[(&str, VariableDef)] = &[
    (
        ELECTRIC_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(ELECTRIC_SUFFIX),
            unit: Unit::Kilowatt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Net electric power (consumption positive)"),
        },
    ),
    (
        GAS_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(GAS_SUFFIX),
            unit: Unit::ThermPerHour,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Fuel input as gas power (combustion fuels; historical name)",
            ),
        },
    ),
    (
        MODE_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(MODE_SUFFIX),
            unit: Unit::Dimensionless,
            kind: VariableKind::Enum {
                labels: hares_types::EnumLabels::Static(hares_types::MODE_LABELS),
            },
            aggregation: Aggregation::Mode,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Operating mode code (the catalogue's mode labels)"),
        },
    ),
    (
        SETPOINT_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(SETPOINT_SUFFIX),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("The active thermostat setpoint"),
        },
    ),
    (
        SOC_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(SOC_SUFFIX),
            unit: Unit::Dimensionless,
            kind: VariableKind::Ratio,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("State of charge"),
        },
    ),
    (
        ENERGY_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(ENERGY_SUFFIX),
            unit: Unit::KilowattHour,
            kind: VariableKind::Energy,
            aggregation: Aggregation::Sum,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "The energy of the step (net electric power times the step)",
            ),
        },
    ),
    (
        REACTIVE_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(REACTIVE_SUFFIX),
            unit: Unit::KilovoltAmpereReactive,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Reactive power (positive = inductive/lagging)"),
        },
    ),
    (
        POWER_FACTOR_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(POWER_FACTOR_SUFFIX),
            unit: Unit::Dimensionless,
            kind: VariableKind::Ratio,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Power factor (P/S, magnitude)"),
        },
    ),
    (
        SCHEDULE_SUFFIX,
        VariableDef {
            name: Cow::Borrowed(SCHEDULE_SUFFIX),
            unit: Unit::Dimensionless,
            kind: VariableKind::State,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "1 when the equipment is scheduled on (mode other than Off)",
            ),
        },
    ),
    (
        "Speed (-)",
        VariableDef {
            name: Cow::Borrowed("Speed (-)"),
            unit: Unit::Dimensionless,
            kind: VariableKind::Enum {
                labels: hares_types::EnumLabels::Static(hares_types::SPEED_INDEX_LABELS),
            },
            aggregation: Aggregation::Mode,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Active compressor speed stage index (0-based)"),
        },
    ),
    (
        "Main Power (kW)",
        VariableDef {
            name: Cow::Borrowed("Main Power (kW)"),
            unit: Unit::Kilowatt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Total input power minus fan power (OCHRE HVAC.py:575)"),
        },
    ),
    (
        "Capacity (W)",
        VariableDef {
            name: Cow::Borrowed("Capacity (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Delivered capacity magnitude (positive)"),
        },
    ),
    (
        "COP (-)",
        VariableDef {
            name: Cow::Borrowed("COP (-)"),
            unit: Unit::Dimensionless,
            kind: VariableKind::Ratio,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Coefficient of performance (AHRI: excludes fan)"),
        },
    ),
];

/// The v7 core-output families after the cooling block: Speed, Main Power,
/// Capacity, COP.
const HVAC_V7_CORE_COLUMNS_START: usize = 9;

/// The end-use aggregate electric power column's declaration. The column
/// exists only for an end use with at least one contributing equipment
/// (the catalogue emits no other), so the zeroed accumulator is the value
/// in every step and the cell is never null.
static END_USE_AGGREGATE_VARIABLE: VariableDef = VariableDef {
    name: Cow::Borrowed(""),
    unit: Unit::Kilowatt,
    kind: VariableKind::Power,
    aggregation: Aggregation::Mean,
    sampling: Sampling::IntervalMean,
    nullable: false,
    source: VariableSource::Dwelling,
    description: Cow::Borrowed("End-use aggregate electric power"),
};

/// A static per-zone-template table entry: the column name is
/// `{prefix}{zone label}{suffix}`.
struct ZoneTemplate {
    prefix: &'static str,
    suffix: &'static str,
    def: VariableDef,
}

macro_rules! zone_template {
    ($prefix:literal, $suffix:literal, $unit:expr, $kind:expr, $agg:expr, $sampling:expr, $desc:literal) => {
        ZoneTemplate {
            prefix: $prefix,
            suffix: $suffix,
            def: VariableDef {
                name: Cow::Borrowed(""),
                unit: $unit,
                kind: $kind,
                aggregation: $agg,
                sampling: $sampling,
                nullable: true,
                source: VariableSource::Dwelling,
                description: Cow::Borrowed($desc),
            },
        }
    };
}

/// The static per-zone-template table, keyed by the zone display name.
static ZONE_TEMP_TEMPLATE: ZoneTemplate = zone_template!(
    "Temperature - ",
    " (C)",
    Unit::Celsius,
    VariableKind::Temperature,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Zone temperature"
);
static INFILTRATION_TEMPLATE: ZoneTemplate = zone_template!(
    "Infiltration Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Infiltration heat gain in the zone"
);
static LWR_TEMPLATE: ZoneTemplate = zone_template!(
    "Interior LWR Exchange - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Interior long-wave radiation exchange activity (gross)"
);
static HEATING_DELIVERED_TEMPLATE: ZoneTemplate = zone_template!(
    "HVAC Heating Delivered - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "HVAC heating delivered to the zone"
);
static COOLING_DELIVERED_TEMPLATE: ZoneTemplate = zone_template!(
    "HVAC Cooling Delivered - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "HVAC cooling delivered to the zone"
);
static HUMIDITY_RATIO_TEMPLATE: ZoneTemplate = zone_template!(
    "Humidity Ratio - ",
    " (kg/kg)",
    Unit::KilogramPerKilogram,
    VariableKind::Ratio,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Zone air humidity ratio"
);
static RELATIVE_HUMIDITY_TEMPLATE: ZoneTemplate = zone_template!(
    "Relative Humidity - ",
    " (%)",
    Unit::Percent,
    VariableKind::Ratio,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Zone air relative humidity"
);
static WINDOW_SOLAR_TEMPLATE: ZoneTemplate = zone_template!(
    "Window Transmitted Solar Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Window transmitted solar reaching the zone"
);
static WALL_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Wall Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net inside-face wall convection into the zone"
);
static FLOOR_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Floor Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net inside-face floor convection into the zone"
);
static ROOF_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Roof Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net inside-face roof convection into the zone"
);
static WINDOW_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Window Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net inside-face window convection into the zone"
);
static INTERNAL_MASS_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Internal Mass Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net inside-face internal-mass convection into the zone"
);
static INTERZONE_PARTITION_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Interzone Partition Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net inside-face inter-zone partition convection into the zone"
);
static INTERZONE_SENSIBLE_HEAT_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Interzone Sensible Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Committed doorway buoyancy sensible exchange net into the zone"
);
static INTERNAL_GAIN_TEMPLATE: ZoneTemplate = zone_template!(
    "Internal Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Internal gains in the zone"
);
static FORCED_VENTILATION_TEMPLATE: ZoneTemplate = zone_template!(
    "Forced Ventilation Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Forced mechanical ventilation heat gain in the zone"
);
static NATURAL_VENTILATION_TEMPLATE: ZoneTemplate = zone_template!(
    "Natural Ventilation Heat Gain - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Natural ventilation heat gain in the zone"
);
static RESIDUAL_TEMPLATE: ZoneTemplate = zone_template!(
    "Zone Air Heat Balance Residual - ",
    " (W)",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Zone air heat-balance residual"
);
static SCHEDULED_HEATING_SETPOINT_TEMPLATE: ZoneTemplate = zone_template!(
    "Scheduled Heating Setpoint - ",
    " (C)",
    Unit::Celsius,
    VariableKind::Temperature,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Scheduled heating setpoint serving the zone"
);
static SCHEDULED_COOLING_SETPOINT_TEMPLATE: ZoneTemplate = zone_template!(
    "Scheduled Cooling Setpoint - ",
    " (C)",
    Unit::Celsius,
    VariableKind::Temperature,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Scheduled cooling setpoint serving the zone"
);
static RUNTIME_HEATING_SETPOINT_TEMPLATE: ZoneTemplate = zone_template!(
    "Runtime Heating Setpoint - ",
    " (C)",
    Unit::Celsius,
    VariableKind::Temperature,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Runtime heating setpoint serving the zone"
);
static RUNTIME_COOLING_SETPOINT_TEMPLATE: ZoneTemplate = zone_template!(
    "Runtime Cooling Setpoint - ",
    " (C)",
    Unit::Celsius,
    VariableKind::Temperature,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Runtime cooling setpoint serving the zone"
);

/// The diagnostics report's variables: the per-step diagnostics the
/// pre-catalogue CSV writer carried, declared once and appended to the
/// catalogue as one block. A verbosity preset never emits them; the
/// diagnostics request alone selects them. The names are the writer's
/// column names, so the report carries the same surface the CSV did; the
/// per-zone names key the zone's id (`zone1_temp_c` is the zone with
/// `ZoneId(1)`), and their sources are per-zone.
macro_rules! diagnostics_variable {
    ($name:literal, $unit:expr, $kind:expr, $agg:expr, $sampling:expr, $desc:literal) => {
        VariableDef {
            name: Cow::Borrowed($name),
            unit: $unit,
            kind: $kind,
            aggregation: $agg,
            sampling: $sampling,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed($desc),
        }
    };
}

static DIAGNOSTICS_STEP: VariableDef = diagnostics_variable!(
    "step",
    Unit::Count,
    VariableKind::Quantity {
        across_homes: AcrossHomes::Sum,
    },
    Aggregation::Sum,
    Sampling::InstantAtEnd,
    "The row's step index"
);
static DIAGNOSTICS_TIMESTAMP_S: VariableDef = diagnostics_variable!(
    "timestamp_s",
    Unit::Second,
    VariableKind::Quantity {
        across_homes: AcrossHomes::Mean,
    },
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "The row's start time as UTC epoch seconds"
);
static DIAGNOSTICS_OUTDOOR_TEMP_C: VariableDef = diagnostics_variable!(
    "outdoor_temp_c",
    Unit::Celsius,
    VariableKind::Temperature,
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Outdoor dry-bulb temperature"
);
static DIAGNOSTICS_ELECTRICAL_NET_W: VariableDef = diagnostics_variable!(
    "electrical_net_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net electric power from the electrical ports (consumption positive)"
);
static DIAGNOSTICS_ELECTRICAL_NET_VAR: VariableDef = diagnostics_variable!(
    "electrical_net_var",
    Unit::VoltAmpereReactive,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Net reactive power from the electrical ports"
);
static DIAGNOSTICS_WINDOW_SOLAR_W: VariableDef = diagnostics_variable!(
    "window_solar_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Window solar gain from the thermal solver's component gains"
);
static DIAGNOSTICS_OPAQUE_SOLAR_LWR_W: VariableDef = diagnostics_variable!(
    "opaque_solar_lwr_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Opaque exterior solar and long-wave absorption from the component gains"
);
static DIAGNOSTICS_INTERIOR_LWR_W: VariableDef = diagnostics_variable!(
    "interior_lwr_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Interior long-wave radiation exchange activity from the component gains"
);
static DIAGNOSTICS_INTERNAL_GAIN_W: VariableDef = diagnostics_variable!(
    "internal_gain_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Non-HVAC internal gains from the component gains"
);
static DIAGNOSTICS_PORT_CONVECTIVE_W: VariableDef = diagnostics_variable!(
    "port_convective_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Total port convective gain (HVAC and appliances)"
);
static DIAGNOSTICS_PORT_RADIANT_W: VariableDef = diagnostics_variable!(
    "port_radiant_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Total port radiant gain distributed to surfaces (HVAC and appliances)"
);
static DIAGNOSTICS_PORT_SHORTWAVE_W: VariableDef = diagnostics_variable!(
    "port_shortwave_w",
    Unit::Watt,
    VariableKind::Power,
    Aggregation::Mean,
    Sampling::IntervalMean,
    "Total port short-wave gain absorbed by the surfaces"
);
static DIAGNOSTICS_AIR_DENSITY: VariableDef = diagnostics_variable!(
    "air_density_kg_m3",
    Unit::KilogramPerCubicMeter,
    VariableKind::Quantity {
        across_homes: AcrossHomes::Mean,
    },
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Outdoor moist-air density used for infiltration mass-flow conversion"
);
static DIAGNOSTICS_GHI: VariableDef = diagnostics_variable!(
    "ghi_w_m2",
    Unit::WattPerSquareMeter,
    VariableKind::Quantity {
        across_homes: AcrossHomes::Mean,
    },
    Aggregation::Mean,
    Sampling::InstantAtEnd,
    "Global horizontal irradiance at this timestep"
);

/// The diagnostics block's per-zone variables: the zone's temperature and
/// the thermal port's sensible and latent gain into it.
fn diagnostics_zone_variables(zone_id: ZoneId) -> Vec<VariableDef> {
    let mut vars = Vec::with_capacity(3);
    let named = |suffix: &str, mut def: VariableDef| {
        def.name = Cow::Owned(format!("zone{}{suffix}", zone_id.0));
        def.source = VariableSource::Zone(zone_id);
        def
    };
    vars.push(named(
        "_temp_c",
        diagnostics_variable!(
            "",
            Unit::Celsius,
            VariableKind::Temperature,
            Aggregation::Mean,
            Sampling::InstantAtEnd,
            "Zone temperature"
        ),
    ));
    vars.push(named(
        "_thermal_gain_w",
        diagnostics_variable!(
            "",
            Unit::Watt,
            VariableKind::Power,
            Aggregation::Mean,
            Sampling::IntervalMean,
            "Total thermal port sensible gain into the zone (HVAC and appliances combined)"
        ),
    ));
    vars.push(named(
        "_latent_gain_w",
        diagnostics_variable!(
            "",
            Unit::Watt,
            VariableKind::Power,
            Aggregation::Mean,
            Sampling::IntervalMean,
            "Thermal port latent gain into the zone"
        ),
    ));
    vars
}

/// A static per-equipment telemetry-derived column: the telemetry key the
/// value is read from at record time, and the column's declaration. The
/// declaration must agree with the merged declaration of that key (an
/// equipment's `TelemetryField`); a disagreement is an assembly error.
struct TelemetryColumn {
    /// The telemetry key the column's value is read from.
    key: &'static str,
    /// The column name suffix after the instance name.
    suffix: &'static str,
    /// The declaration.
    def: VariableDef,
}

macro_rules! telemetry_column {
    ($key:literal, $suffix:literal, $unit:expr, $kind:expr, $agg:expr, $sampling:expr, $desc:literal) => {
        TelemetryColumn {
            key: $key,
            suffix: $suffix,
            def: VariableDef {
                name: Cow::Borrowed($suffix),
                unit: $unit,
                kind: $kind,
                aggregation: $agg,
                sampling: $sampling,
                nullable: true,
                source: VariableSource::Dwelling,
                description: Cow::Borrowed($desc),
            },
        }
    };
    // The not-nullable form: a quantity that is physically zero when its
    // component is inactive, so the producer substitutes 0.0 for an absent
    // channel and a missing value is a wiring defect, never a null.
    ($key:literal, $suffix:literal, $unit:expr, $kind:expr, $agg:expr, $sampling:expr, $desc:literal, not_nullable) => {
        TelemetryColumn {
            key: $key,
            suffix: $suffix,
            def: VariableDef {
                name: Cow::Borrowed($suffix),
                unit: $unit,
                kind: $kind,
                aggregation: $agg,
                sampling: $sampling,
                nullable: false,
                source: VariableSource::Dwelling,
                description: Cow::Borrowed($desc),
            },
        }
    };
}

/// Verbosity 7: heat-pump-heater telemetry columns (defrost, ER power).
static HP_HEATER_V7_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "defrost_cycle_state",
        "Defrost State (-)",
        Unit::Dimensionless,
        VariableKind::State,
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Defrost cycle state code"
    ),
    telemetry_column!(
        "backup_er_kw",
        "ER Power (kW)",
        Unit::Kilowatt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Backup electric resistance power during ER-only or HP+ER modes",
        not_nullable
    ),
];

/// Verbosity 7: cooling-equipment telemetry columns (SHR, latent gains).
static COOLING_V7_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "shr",
        "SHR (-)",
        Unit::Dimensionless,
        VariableKind::Ratio,
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Sensible heat ratio (post-degradation)"
    ),
    telemetry_column!(
        "latent_gains_w",
        "Latent Gains (W)",
        Unit::Watt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Pre-DSE gross latent cooling scaled by space fraction",
        not_nullable
    ),
];

/// Verbosity 7: per-equipment HVAC telemetry columns (fan power, runtime
/// fraction); the CoreOutput-read v7 families are in CORE_OUTPUT_VARIABLES.
static HVAC_V7_TELEMETRY_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "fan_kw",
        "Fan Power (kW)",
        Unit::Kilowatt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Fan electric power",
        not_nullable
    ),
    telemetry_column!(
        "runtime_fraction",
        "Runtime Fraction (-)",
        Unit::Dimensionless,
        VariableKind::Ratio,
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Runtime fraction (PLR/PLF)",
        not_nullable
    ),
];

/// Verbosity 8: HVAC telemetry diagnostic columns.
static HVAC_V8_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "supply_temp_c",
        "Supply Temperature (C)",
        Unit::Celsius,
        VariableKind::Temperature,
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Supply temperature"
    ),
    telemetry_column!(
        "return_temp_c",
        "Return Temperature (C)",
        Unit::Celsius,
        VariableKind::Temperature,
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Return temperature"
    ),
    telemetry_column!(
        "compressor_power_w",
        "Compressor Power (W)",
        Unit::Watt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Compressor electric power"
    ),
    telemetry_column!(
        "compressor_kw",
        "Compressor Power (kW)",
        Unit::Kilowatt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Compressor electric power (space-fraction scaled)"
    ),
    telemetry_column!(
        "fan_electric_w",
        "Fan Electric Power (W)",
        Unit::Watt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Fan electric power (grid-side)"
    ),
    telemetry_column!(
        "fan_power_w",
        "Fan Power (W)",
        Unit::Watt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Fan power (air-side)"
    ),
    telemetry_column!(
        "min_on_time_s",
        "Min On Time (s)",
        Unit::Second,
        VariableKind::Quantity {
            across_homes: AcrossHomes::Mean,
        },
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Minimum compressor on-time from the thermostat FSM"
    ),
    telemetry_column!(
        "min_off_time_s",
        "Min Off Time (s)",
        Unit::Second,
        VariableKind::Quantity {
            across_homes: AcrossHomes::Mean,
        },
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Minimum compressor off-time from the thermostat FSM"
    ),
];

/// Verbosity 8: heat-pump-heater telemetry diagnostic columns.
static HP_HEATER_V8_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "supply_air_temp_c",
        "Supply Air Temperature (C)",
        Unit::Celsius,
        VariableKind::Temperature,
        Aggregation::Mean,
        Sampling::InstantAtEnd,
        "Supply air temperature"
    ),
    telemetry_column!(
        "pan_heater_kw",
        "Pan Heater Power (kW)",
        Unit::Kilowatt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Pan heater electric power"
    ),
    telemetry_column!(
        "crankcase_kw",
        "Crankcase Power (kW)",
        Unit::Kilowatt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Crankcase heater electric power"
    ),
    telemetry_column!(
        "hp_capacity_w",
        "Heat Pump Capacity (W)",
        Unit::Watt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Heat pump capacity delivered"
    ),
    telemetry_column!(
        "er_capacity_w",
        "ER Capacity (W)",
        Unit::Watt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Electric resistance capacity delivered"
    ),
];

/// Verbosity 8: PV telemetry diagnostic columns.
static PV_V8_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "dc_power_kw",
        "DC Power (kW)",
        Unit::Kilowatt,
        VariableKind::Power,
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Total PV DC output power before inverter efficiency and curtailment"
    ),
    telemetry_column!(
        "irradiance_w_m2",
        "Irradiance (W/m2)",
        Unit::WattPerSquareMeter,
        VariableKind::Quantity {
            across_homes: AcrossHomes::Mean,
        },
        Aggregation::Mean,
        Sampling::IntervalMean,
        "Capacity-weighted average incident irradiance"
    ),
];

/// Verbosity 8: EV telemetry diagnostic columns. The unit is the equipment
/// declarations' canonical symbol (`ev/telemetry.rs` declares both channels
/// `code_code`): the declaration is the authority and this table mirrors
/// it. The fleet's unit-keyed rules resolve `code` through their fallback
/// (Mean over time, WeightedSum across homes) until they fold by kind.
static EV_V8_COLUMNS: &[TelemetryColumn] = &[
    telemetry_column!(
        "connection_state",
        "Connection State (-)",
        Unit::Code,
        VariableKind::Enum {
            labels: hares_types::EnumLabels::Static(hares_types::EV_CONNECTION_STATE_LABELS),
        },
        Aggregation::Mode,
        Sampling::InstantAtEnd,
        "Connection state (0=home plugged in, 1=away plugged in, 2=disconnected)"
    ),
    telemetry_column!(
        "charging_level",
        "Charging Level (-)",
        Unit::Code,
        VariableKind::Enum {
            labels: hares_types::EnumLabels::Static(hares_types::EV_CHARGING_LEVEL_LABELS),
        },
        Aggregation::Mode,
        Sampling::InstantAtEnd,
        "Charging level (1=L1, 2=L2)"
    ),
];

/// The dwelling-level static table as `(name, def, min_verbosity,
/// observe_only)` triples, in block order within their verbosity level.
#[allow(clippy::type_complexity)]
static DWELLING_VARIABLES: &[(&str, VariableDef, u8, bool)] = &[
    (
        "Total Electric Power (kW)",
        VariableDef {
            name: Cow::Borrowed("Total Electric Power (kW)"),
            unit: Unit::Kilowatt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Net electric power for the whole dwelling"),
        },
        0,
        false,
    ),
    (
        "Total Gas Power (therms/hour)",
        VariableDef {
            name: Cow::Borrowed("Total Gas Power (therms/hour)"),
            unit: Unit::ThermPerHour,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Gas power for the whole dwelling"),
        },
        0,
        false,
    ),
    (
        "Total Reactive Power (kVAR)",
        VariableDef {
            name: Cow::Borrowed("Total Reactive Power (kVAR)"),
            unit: Unit::KilovoltAmpereReactive,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Net reactive power for the whole dwelling"),
        },
        0,
        false,
    ),
    (
        "Outdoor Dry Bulb (C)",
        VariableDef {
            name: Cow::Borrowed("Outdoor Dry Bulb (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Outdoor dry-bulb temperature"),
        },
        0,
        false,
    ),
    (
        "Temperature - Indoor (C)",
        VariableDef {
            name: Cow::Borrowed("Temperature - Indoor (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Conditioned-floor-area weighted mean indoor zone temperature (conditioned indoor zones only)",
            ),
        },
        0,
        false,
    ),
    (
        "Unmet HVAC Load (C)",
        VariableDef {
            name: Cow::Borrowed("Unmet HVAC Load (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Unmet HVAC load as the temperature gap; single-zone only, null on multi-zone reports (use the per-zone metrics)",
            ),
        },
        2,
        false,
    ),
    (
        "Temperature - Ground (C)",
        VariableDef {
            name: Cow::Borrowed("Temperature - Ground (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Ground temperature"),
        },
        2,
        false,
    ),
    (
        "HVAC Heating Delivered (W)",
        VariableDef {
            name: Cow::Borrowed("HVAC Heating Delivered (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("HVAC heating delivered to the indoor zone"),
        },
        4,
        false,
    ),
    (
        "HVAC Cooling Delivered (W)",
        VariableDef {
            name: Cow::Borrowed("HVAC Cooling Delivered (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("HVAC cooling delivered to the indoor zone"),
        },
        4,
        false,
    ),
    (
        "Net Sensible Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Net Sensible Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Direct heat injections on the indoor zone air"),
        },
        5,
        false,
    ),
    (
        "HVAC Duct Losses (W)",
        VariableDef {
            name: Cow::Borrowed("HVAC Duct Losses (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Nonnegative net duct-loss magnitude summed across every HVAC equipment, clamped at zero on a net gain",
            ),
        },
        5,
        false,
    ),
    (
        "Window Transmitted Solar Gain (W)",
        VariableDef {
            name: Cow::Borrowed("Window Transmitted Solar Gain (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Through-glass transmitted solar gain (Envelope.py:1160)"),
        },
        6,
        false,
    ),
    (
        "Infiltration Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Infiltration Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Infiltration heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Forced Ventilation Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Forced Ventilation Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Forced ventilation heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Natural Ventilation Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Natural ventilation heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Natural Ventilation AFN Flow (m3/s)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation AFN Flow (m3/s)"),
            unit: Unit::CubicMeterPerSecond,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Sum,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Natural ventilation exchange solved from the AFN pressure balance",
            ),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Single-Sided Floor (m3/s)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Single-Sided Floor (m3/s)"),
            unit: Unit::CubicMeterPerSecond,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Sum,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Warren & Parkins single-sided natural ventilation floor"),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Floor Active (bool)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Floor Active (bool)"),
            unit: Unit::Boolean,
            kind: VariableKind::State,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Whether the single-sided floor exceeded the solved AFN exchange",
            ),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Zone Pressure (Pa)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Zone Pressure (Pa)"),
            unit: Unit::Pascal,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Zone reference pressure the AFN mass balance solved"),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Mass Residual (kg/s)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Mass Residual (kg/s)"),
            unit: Unit::KilogramPerSecond,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Sum,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Converged AFN mass-balance residual"),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Iterations (count)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Iterations (count)"),
            unit: Unit::Count,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Sum,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Newton iterations the AFN mass balance took"),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Scheduled Open Fraction",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Scheduled Open Fraction"),
            unit: Unit::Dimensionless,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Requested operable-window fraction before the HVAC interlock",
            ),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation Effective Open Fraction",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation Effective Open Fraction"),
            unit: Unit::Dimensionless,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Operable-window fraction actually fed to the AFN solver"),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation HVAC Interlocked (bool)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation HVAC Interlocked (bool)"),
            unit: Unit::Boolean,
            kind: VariableKind::State,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Whether the HVAC interlock forced operable windows closed this step",
            ),
        },
        6,
        true,
    ),
    (
        "Natural Ventilation HVAC Delivery Call (bool)",
        VariableDef {
            name: Cow::Borrowed("Natural Ventilation HVAC Delivery Call (bool)"),
            unit: Unit::Boolean,
            kind: VariableKind::State,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Whether an indoor space-conditioning unit called or delivered this step",
            ),
        },
        6,
        true,
    ),
    (
        "Internal Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Internal Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Internal heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Interior LWR Exchange - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Interior LWR Exchange - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Interior long-wave radiation exchange activity (gross)"),
        },
        6,
        false,
    ),
    (
        "Opaque Surface Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Opaque Surface Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Net conduction from opaque envelope surfaces into the indoor zone",
            ),
        },
        6,
        false,
    ),
    (
        "Duct Loss Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Duct Loss Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Signed duct loss deposited into modeled unconditioned duct zones in the active delivery direction, zero when duct-zone exchange assists the active delivery direction (duct heat gain to the airstream in heating, or duct heat removal from the airstream in cooling)",
            ),
        },
        6,
        false,
    ),
    (
        "Roof Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Roof Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Roof heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Floor Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Floor Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Floor heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Wall Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Wall Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Wall heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Window Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Window Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Window heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Internal Mass Heat Gain - Indoor (W)",
        VariableDef {
            name: Cow::Borrowed("Internal Mass Heat Gain - Indoor (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Internal mass heat gain in the indoor zone"),
        },
        6,
        false,
    ),
    (
        "Zone Air Heat Balance Residual (W)",
        VariableDef {
            name: Cow::Borrowed("Zone Air Heat Balance Residual (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Zone air heat-balance residual (the E+ Output:Diagnostics analogue)",
            ),
        },
        6,
        false,
    ),
    (
        "Residual Ideal HVAC Delivered (W)",
        VariableDef {
            name: Cow::Borrowed("Residual Ideal HVAC Delivered (W)"),
            unit: Unit::Watt,
            kind: VariableKind::Power,
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Sequential-allocation residual ideal capacity, not a physical HVAC delivery",
            ),
        },
        6,
        true,
    ),
    (
        "Hot Water Mains Temperature (C)",
        VariableDef {
            name: Cow::Borrowed("Hot Water Mains Temperature (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Hot water mains temperature"),
        },
        7,
        false,
    ),
    (
        "Scheduled Heating Setpoint (C)",
        VariableDef {
            name: Cow::Borrowed("Scheduled Heating Setpoint (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Schedule-stage heating setpoint before runtime override; single-zone only, null on multi-zone reports (use the per-zone setpoints)",
            ),
        },
        7,
        false,
    ),
    (
        "Scheduled Cooling Setpoint (C)",
        VariableDef {
            name: Cow::Borrowed("Scheduled Cooling Setpoint (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Schedule-stage cooling setpoint before runtime override; single-zone only, null on multi-zone reports (use the per-zone setpoints)",
            ),
        },
        7,
        false,
    ),
    (
        "Runtime Heating Setpoint (C)",
        VariableDef {
            name: Cow::Borrowed("Runtime Heating Setpoint (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Runtime-override heating setpoint; single-zone only, null on multi-zone reports (use the per-zone setpoints)",
            ),
        },
        7,
        false,
    ),
    (
        "Runtime Cooling Setpoint (C)",
        VariableDef {
            name: Cow::Borrowed("Runtime Cooling Setpoint (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed(
                "Runtime-override cooling setpoint; single-zone only, null on multi-zone reports (use the per-zone setpoints)",
            ),
        },
        7,
        false,
    ),
    // The grid service's instantaneous frequency: in no verbosity preset
    // (no preset's schema carries it, so no golden moves), selected by
    // name. Written unconditionally every step, so a runtime
    // `set_frequency` disturbance is recorded.
    (
        "Grid Frequency (Hz)",
        VariableDef {
            name: Cow::Borrowed("Grid Frequency (Hz)"),
            unit: Unit::Hertz,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: false,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Instantaneous grid frequency"),
        },
        9,
        false,
    ),
    // The engine's per-step weather channels (the resample_weather row):
    // in no verbosity preset (no preset's schema carries them, so no
    // golden moves), selected by name.
    (
        "Outdoor Humidity Ratio (kg/kg)",
        VariableDef {
            name: Cow::Borrowed("Outdoor Humidity Ratio (kg/kg)"),
            unit: Unit::KilogramPerKilogram,
            kind: VariableKind::Ratio,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Outdoor humidity ratio"),
        },
        9,
        false,
    ),
    (
        "Outdoor Pressure (kPa)",
        VariableDef {
            name: Cow::Borrowed("Outdoor Pressure (kPa)"),
            unit: Unit::Kilopascal,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Outdoor air pressure"),
        },
        9,
        false,
    ),
    (
        "Wind Speed (m/s)",
        VariableDef {
            name: Cow::Borrowed("Wind Speed (m/s)"),
            unit: Unit::MeterPerSecond,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Outdoor wind speed"),
        },
        9,
        false,
    ),
    (
        "Sky Temperature (C)",
        VariableDef {
            name: Cow::Borrowed("Sky Temperature (C)"),
            unit: Unit::Celsius,
            kind: VariableKind::Temperature,
            aggregation: Aggregation::Mean,
            sampling: Sampling::InstantAtEnd,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Sky temperature"),
        },
        9,
        false,
    ),
    (
        "GHI (W/m2)",
        VariableDef {
            name: Cow::Borrowed("GHI (W/m2)"),
            unit: Unit::WattPerSquareMeter,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Horizontal global irradiance"),
        },
        9,
        false,
    ),
    (
        "DNI (W/m2)",
        VariableDef {
            name: Cow::Borrowed("DNI (W/m2)"),
            unit: Unit::WattPerSquareMeter,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Direct normal irradiance"),
        },
        9,
        false,
    ),
    (
        "DHI (W/m2)",
        VariableDef {
            name: Cow::Borrowed("DHI (W/m2)"),
            unit: Unit::WattPerSquareMeter,
            kind: VariableKind::Quantity {
                across_homes: AcrossHomes::Mean,
            },
            aggregation: Aggregation::Mean,
            sampling: Sampling::IntervalMean,
            nullable: true,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("Diffuse horizontal irradiance"),
        },
        9,
        false,
    ),
];

/// Builds the Arrow output schema from the catalogue at `verbosity`: the
/// `Time` label, then every catalogue variable emitted at the verbosity,
/// preserving catalogue order. With `diagnostics`, the diagnostics block
/// appends last, each of its fields marked so the row plan's freeze
/// resolves the block from the schema alone. Field metadata carries the
/// declared rules the aggregation readers resolve (see `variable_field`);
/// the schema metadata carries the catalogue digest.
#[must_use]
pub fn build_schema(catalogue: &Catalogue, verbosity: u8, diagnostics: bool) -> Schema {
    let mut fields = vec![time_field()];

    for var in catalogue.variables_at_verbosity(verbosity) {
        fields.push(variable_field(var));
    }

    if diagnostics {
        for var in catalogue.diagnostics_variables() {
            fields.push(diagnostics_field(var));
        }
    }

    Schema::new_with_metadata(fields, schema_metadata(catalogue))
}

/// The output schema's Time field: a millisecond timestamp with no
/// embedded time zone, never null. The value is the row's naive local
/// wall-clock milliseconds; the schema metadata's `hares:utc_offset_s`
/// (added per run at the recorder freeze) recovers the instant.
#[must_use]
pub fn time_field() -> arrow::datatypes::FieldRef {
    std::sync::Arc::new(Field::new(
        TIMESTAMP_COL,
        DataType::Timestamp(TimeUnit::Millisecond, None),
        false,
    ))
}

/// One variable's Arrow field: the column name, `Float64`, the
/// declaration's nullability, and the field metadata the aggregation
/// readers resolve the declared rules from: the `unit` (no entry for
/// [`Unit::None`]), an [`VariableKind::Enum`] variable's `enum_labels`
/// label count (the mode columns' unit is the dimensionless `-`, so no
/// unit string identifies an Enum column), and every variable's declared
/// `kind`, over-time `aggregation` and, for a `Quantity`, its
/// `across_homes` rule.
#[must_use]
pub fn variable_field(var: &VariableDef) -> arrow::datatypes::FieldRef {
    let mut metadata = std::collections::HashMap::new();
    if var.unit != Unit::None {
        metadata.insert("unit".to_string(), var.unit.symbol().to_string());
    }
    if let VariableKind::Enum { labels } = &var.kind {
        metadata.insert("enum_labels".to_string(), labels.len().to_string());
    }
    metadata.insert("kind".to_string(), var.kind.tag().to_string());
    metadata.insert("aggregation".to_string(), var.aggregation.tag().to_string());
    if let VariableKind::Quantity { across_homes } = &var.kind {
        metadata.insert("across_homes".to_string(), across_homes.tag().to_string());
    }
    let field = Field::new(var.name.as_ref(), DataType::Float64, var.nullable);
    std::sync::Arc::new(field.with_metadata(metadata))
}

/// One diagnostics block's Arrow field: the column name, `Float64`, the
/// declaration's nullability, the variable's field metadata (the same
/// entries `variable_field` writes), and the block's own marker the row
/// plan's freeze resolves the selection from.
fn diagnostics_field(var: &VariableDef) -> arrow::datatypes::FieldRef {
    let mut metadata = std::collections::HashMap::new();
    if var.unit != Unit::None {
        metadata.insert("unit".to_string(), var.unit.symbol().to_string());
    }
    metadata.insert("kind".to_string(), var.kind.tag().to_string());
    metadata.insert("aggregation".to_string(), var.aggregation.tag().to_string());
    if let VariableKind::Quantity { across_homes } = &var.kind {
        metadata.insert("across_homes".to_string(), across_homes.tag().to_string());
    }
    metadata.insert(DIAGNOSTICS_METADATA_KEY.to_string(), "true".to_string());
    std::sync::Arc::new(
        Field::new(var.name.as_ref(), DataType::Float64, var.nullable).with_metadata(metadata),
    )
}

/// Builds the Arrow output schema of a `Diagnostics`-selected report: the
/// `Time` label, then the diagnostics block's fields, each marked so the
/// row plan's freeze resolves the block from the schema alone.
#[must_use]
pub fn build_schema_for_diagnostics(catalogue: &Catalogue) -> Schema {
    let mut fields = vec![time_field()];
    for var in catalogue.diagnostics_variables() {
        fields.push(diagnostics_field(var));
    }
    Schema::new_with_metadata(fields, schema_metadata(catalogue))
}

/// The schema metadata every schema builder carries: the catalogue digest
/// naming the catalogue the schema's variables come from. The run's site
/// offset joins it at the recorder freeze (the dwelling's
/// `hares:utc_offset_s`), the one key the schema builders cannot know.
fn schema_metadata(catalogue: &Catalogue) -> std::collections::HashMap<String, String> {
    let mut metadata = std::collections::HashMap::new();
    metadata.insert("hares:catalogue_digest".to_string(), catalogue.digest());
    metadata
}

/// Builds the Arrow output schema from an explicit column set: the `Time`
/// label, then every named catalogue variable in the given order. The
/// schema of a `Named` or `Pattern` report's selection; unknown names are
/// skipped (the resolver never hands one over), and so are columns the
/// active feature set cannot emit (the observe gate, as
/// [`build_schema`] honours it).
#[must_use]
pub fn build_schema_for_columns(catalogue: &Catalogue, names: &[String]) -> Schema {
    let mut fields = vec![time_field()];
    let mut max_verbosity = 0u8;
    for name in names {
        let Some(var) = catalogue.resolve(name) else {
            continue;
        };
        let Some((min_v, observe_only)) = catalogue.tag(name) else {
            continue;
        };
        if observe_only && !cfg!(feature = "observe") {
            continue;
        }
        max_verbosity = max_verbosity.max(min_v);
        // A diagnostics variable keeps the block's marker, so a schema
        // built from explicit columns (the union the reports' selections
        // resolve to) still freezes the block's producer bindings.
        let field = if catalogue
            .diagnostics_variables()
            .iter()
            .any(|d| d.name == var.name)
        {
            diagnostics_field(var)
        } else {
            variable_field(var)
        };
        fields.push(field);
    }
    Schema::new_with_metadata(fields, schema_metadata(catalogue))
}

/// Builds a catalogue from spec-shaped inputs (no live descriptors) and
/// derives the schema from it: the compatibility path the spec-based
/// callers and tests use. Equipment ids are positional.
///
/// The typed declarations come from the class's own declared surface
/// (`hares_equipment::class_declared_surface`): the end use, the core
/// capabilities and the declared telemetry the class's constructor
/// declares. A spec whose name is not a registered class declares no
/// surface and rolls up under `EndUse::OTHER` with no capabilities and
/// no declarations.
#[must_use]
pub fn build_schema_for_specs(
    equipment_list: &[EquipmentSpec],
    verbosity: u8,
    zone_names: &[(ZoneId, String)],
) -> Schema {
    let input = CatalogueInput {
        equipment: equipment_list
            .iter()
            .enumerate()
            .map(|(i, spec)| {
                let (end_use, declared_end_uses, is_dual_mode_hvac, core_capabilities, telemetry) =
                    match hares_equipment::class_declared_surface(&spec.name) {
                        Some(surface) => (
                            surface.end_use,
                            surface.declared_end_uses,
                            surface.is_dual_mode_hvac,
                            surface.core_capabilities,
                            surface.telemetry,
                        ),
                        None => (
                            EndUse::OTHER,
                            vec![EndUse::OTHER],
                            false,
                            CoreCapabilities::default(),
                            Vec::new(),
                        ),
                    };
                CatalogueEquipment {
                    name: spec.name.clone(),
                    instance_name: spec.instance_name.clone(),
                    id: EquipmentId(u32::try_from(i + 1).expect("equipment count")),
                    fuel: spec.fuel_type,
                    declared_end_uses,
                    is_dual_mode_hvac,
                    end_use,
                    core_capabilities,
                    telemetry,
                    has_integrated_dc_pv: false,
                    publishes_declared_telemetry_columns: false,
                }
            })
            .collect(),
        zones: zone_names.to_vec(),
        zone_metrics: Vec::new(),
        actors: Vec::new(),
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    match build_catalogue(&input) {
        Ok(catalogue) => build_schema(&catalogue, verbosity, false),
        // The spec path cannot produce duplicates the live path could not
        // (the same declared surfaces, the same names); a panic here is a
        // bug in the static tables, not an input error.
        Err(err) => panic!("catalogue build failed from specs: {err}"),
    }
}

/// The digest's canonical encoding, pinned against a byte string the test
/// writes out by the documented rule, over a two-variable catalogue.
#[cfg(test)]
mod digest_tests {
    use std::borrow::Cow;
    use std::collections::HashMap;

    use hares_types::{Aggregation, Sampling, Unit, VariableKind};

    use super::{Catalogue, CatalogueError, VarTag, VariableDef, VariableSource};

    fn def(name: &str, unit: Unit, kind: VariableKind, nullable: bool) -> VariableDef {
        VariableDef {
            name: Cow::Owned(name.to_string()),
            unit,
            aggregation: if matches!(kind, VariableKind::Energy) {
                Aggregation::Sum
            } else {
                Aggregation::Mean
            },
            sampling: if nullable {
                Sampling::InstantAtStart
            } else {
                Sampling::IntervalMean
            },
            nullable,
            source: VariableSource::Dwelling,
            description: Cow::Borrowed("digest test variable"),
            kind,
        }
    }

    fn catalogue_from_defs(defs: Vec<VariableDef>) -> Catalogue {
        let tags: Vec<VarTag> = defs
            .iter()
            .map(|_| VarTag {
                min_verbosity: 0,
                observe_only: false,
                diagnostics: false,
            })
            .collect();
        let index = defs
            .iter()
            .enumerate()
            .map(|(i, def)| (def.name.to_string(), i))
            .collect::<HashMap<_, _>>();
        Catalogue {
            defs,
            tags,
            index,
            telemetry_keys: HashMap::new(),
            equipment_names: Vec::new(),
            equipment_end_uses: Vec::new(),
            equipment_declared_end_uses: Vec::new(),
            multi_zone: false,
            zone_metrics: Vec::new(),
        }
    }

    fn two_variable_catalogue() -> Catalogue {
        catalogue_from_defs(vec![
            def(
                "Total Electric Power (kW)",
                Unit::Kilowatt,
                VariableKind::Power,
                false,
            ),
            def(
                "Temperature - Indoor (C)",
                Unit::Celsius,
                VariableKind::Temperature,
                true,
            ),
        ])
    }

    #[test]
    fn catalogue_digest_is_canonical() {
        use sha2::Digest as _;

        let catalogue = two_variable_catalogue();
        // The byte string the rule writes for these two variables, by
        // hand: the header line, then per variable its fields, each
        // preceded by the NUL byte, terminated with a newline.
        let canonical: &[u8] = b"hares-catalogue-v1\n\
            \x00Total Electric Power (kW)\x00power\x00mean\x00interval-mean\x00kW\x000\n\
            \x00Temperature - Indoor (C)\x00temperature\x00mean\x00instant-at-start\x00C\x001\n";
        let mut hasher = sha2::Sha256::default();
        hasher.update(canonical);
        let expected = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert_eq!(
            catalogue.digest(),
            expected,
            "the digest is the SHA-256 of the canonical byte string"
        );
    }

    #[test]
    fn catalogue_digest_changes_when_a_variable_changes() {
        let catalogue = two_variable_catalogue();
        let changed = catalogue
            .variables()
            .iter()
            .map(|var| {
                let mut var = var.clone();
                if var.name == "Temperature - Indoor (C)" {
                    var.nullable = !var.nullable;
                }
                var
            })
            .collect::<Vec<_>>();
        assert_ne!(
            catalogue.digest(),
            catalogue_from_defs(changed).digest(),
            "a nullability change is a catalogue change and moves the digest"
        );
    }

    #[test]
    fn catalogue_digest_is_order_sensitive() {
        let catalogue = two_variable_catalogue();
        let swapped = catalogue
            .variables()
            .iter()
            .rev()
            .cloned()
            .collect::<Vec<_>>();
        assert_ne!(
            catalogue.digest(),
            catalogue_from_defs(swapped).digest(),
            "the digest covers schema order: the same variables in another order"
        );
    }

    #[test]
    fn catalogue_digest_metadata_matches() {
        let catalogue = two_variable_catalogue();
        let digest = catalogue.digest();
        let schema = super::build_schema(&catalogue, 0, false);
        assert_eq!(
            schema
                .metadata()
                .get("hares:catalogue_digest")
                .map(String::as_str),
            Some(digest.as_str()),
            "the schema's digest metadata is the hex of Catalogue::digest()"
        );
    }

    #[test]
    fn catalogue_from_defs_validates_every_definition() {
        let mut mismatch = def(
            "Total Energy (kWh)",
            Unit::KilowattHour,
            VariableKind::Energy,
            false,
        );
        mismatch.aggregation = Aggregation::Mean;
        let err = Catalogue::from_defs(vec![
            def(
                "Total Electric Power (kW)",
                Unit::Kilowatt,
                VariableKind::Power,
                false,
            ),
            mismatch,
        ])
        .expect_err("an aggregation that contradicts the kind is refused");
        assert!(
            matches!(err, CatalogueError::AggregationMismatch { .. }),
            "the typed error names the variable's mismatch: {err}"
        );
    }

    #[test]
    fn catalogue_from_defs_refuses_an_empty_list() {
        let err = Catalogue::from_defs(Vec::new()).expect_err("a catalogue must carry variables");
        assert!(
            matches!(err, CatalogueError::NoVariables),
            "the empty list is the no-variables error: {err}"
        );
    }
}

/// Host-implemented equipment's declared telemetry columns: the opt-in
/// emission, its metadata preservation, and the fail-closed collision
/// checks.
#[cfg(test)]
mod host_equipment_columns_tests {
    use std::borrow::Cow;
    use std::sync::Arc;

    use hares_types::{
        Aggregation, CoreCapabilities, EndUse, EnumLabels, EquipmentId, FuelType, Sampling,
        TelemetryField, Unit, VariableKind,
    };

    use super::{
        CatalogueEquipment, CatalogueError, CatalogueInput, VariableSource, build_catalogue,
        build_schema,
    };

    fn field(
        name: &'static str,
        unit: Unit,
        kind: VariableKind,
        aggregation: Aggregation,
        sampling: Sampling,
        nullable: bool,
    ) -> TelemetryField {
        TelemetryField {
            name: Cow::Borrowed(name),
            unit,
            kind,
            aggregation,
            sampling,
            nullable,
            description: Cow::Borrowed("a host-declared channel"),
        }
    }

    fn host_equipment(
        name: &str,
        id: u32,
        instance_name: Option<&str>,
        publishes: bool,
        telemetry: Vec<TelemetryField>,
    ) -> CatalogueEquipment {
        CatalogueEquipment {
            name: name.to_string(),
            instance_name: instance_name.map(str::to_string),
            id: EquipmentId(id),
            fuel: FuelType::Electric,
            end_use: EndUse::OTHER,
            core_capabilities: CoreCapabilities::empty(),
            telemetry,
            declared_end_uses: vec![EndUse::OTHER],
            is_dual_mode_hvac: false,
            has_integrated_dc_pv: false,
            publishes_declared_telemetry_columns: publishes,
        }
    }

    fn catalogue_input(equipment: Vec<CatalogueEquipment>) -> CatalogueInput {
        CatalogueInput {
            equipment,
            zones: Vec::new(),
            zone_metrics: Vec::new(),
            actors: Vec::new(),
            buses: Vec::new(),
            island_components: Vec::new(),
            has_immediate_transfer: false,
            multi_zone: false,
            doorways: Vec::new(),
        }
    }

    fn declared_fields() -> Vec<TelemetryField> {
        vec![
            field(
                "heat_power",
                Unit::Watt,
                VariableKind::Power,
                Aggregation::Mean,
                Sampling::IntervalMean,
                false,
            ),
            field(
                "soc",
                Unit::Dimensionless,
                VariableKind::Ratio,
                Aggregation::Mean,
                Sampling::InstantAtEnd,
                true,
            ),
        ]
    }

    #[test]
    fn host_declared_columns_are_emitted_at_every_verbosity_in_declared_order() {
        let input = catalogue_input(vec![host_equipment(
            "MyHeater",
            1,
            None,
            true,
            declared_fields(),
        )]);
        let catalogue = build_catalogue(&input).expect("the host catalogue builds");

        let power = catalogue
            .resolve("equipment:MyHeater:heat_power")
            .expect("the declared power column is catalogued");
        assert_eq!(power.unit, Unit::Watt, "the field's unit is preserved");
        assert_eq!(power.kind, VariableKind::Power);
        assert_eq!(power.aggregation, Aggregation::Mean);
        assert_eq!(power.sampling, Sampling::IntervalMean);
        assert!(!power.nullable, "the field's nullability is preserved");
        assert_eq!(power.description, "a host-declared channel");
        assert_eq!(
            power.source,
            VariableSource::Equipment(EquipmentId(1)),
            "the column's source is the owning equipment's id"
        );
        assert_eq!(
            catalogue.tag("equipment:MyHeater:heat_power"),
            Some((0, false)),
            "host columns are present at every verbosity"
        );
        assert_eq!(
            catalogue.telemetry_key("equipment:MyHeater:heat_power"),
            Some("heat_power"),
            "the column reads its declared field's key"
        );
        let soc = catalogue
            .resolve("equipment:MyHeater:soc")
            .expect("the declared state column is catalogued");
        assert_eq!(soc.unit, Unit::Dimensionless);
        assert_eq!(soc.kind, VariableKind::Ratio);
        assert_eq!(soc.aggregation, Aggregation::Mean);
        assert_eq!(soc.sampling, Sampling::InstantAtEnd);
        assert!(soc.nullable, "the nullable field stays nullable");
        assert_eq!(soc.description, "a host-declared channel");

        // Declared order is preserved in schema order.
        let names: Vec<&str> = catalogue
            .variables()
            .iter()
            .map(|v| v.name.as_ref())
            .collect();
        let power_pos = names
            .iter()
            .position(|n| *n == "equipment:MyHeater:heat_power")
            .expect("power column present");
        let soc_pos = names
            .iter()
            .position(|n| *n == "equipment:MyHeater:soc")
            .expect("soc column present");
        assert!(
            power_pos < soc_pos,
            "columns follow the field declaration order"
        );

        // Present at verbosity 0, with the declared unit in the Arrow
        // schema's metadata.
        let schema = build_schema(&catalogue, 0, false);
        let power_field = schema
            .field_with_name("equipment:MyHeater:heat_power")
            .expect("the host column is in the verbosity-0 schema");
        assert_eq!(
            power_field.metadata().get("unit").map(String::as_str),
            Some("W")
        );
        assert!(schema.field_with_name("equipment:MyHeater:soc").is_ok());
    }

    #[test]
    fn host_declared_columns_preserve_enum_labels_and_across_homes_metadata() {
        let input = catalogue_input(vec![host_equipment(
            "MyHeater",
            1,
            None,
            true,
            vec![
                TelemetryField::code_code("mode", &["off", "low", "high"], "operating mode"),
                TelemetryField::stock_kwh("stored", "stored energy"),
            ],
        )]);
        let catalogue = build_catalogue(&input).expect("the host catalogue builds");
        let mode_def = catalogue
            .resolve("equipment:MyHeater:mode")
            .expect("the enum declaration is catalogued");
        assert_eq!(
            mode_def.kind,
            TelemetryField::code_code("mode", &["off", "low", "high"], "operating mode").kind,
            "the complete enum label table is preserved, not only its count"
        );
        assert_eq!(mode_def.description, "operating mode");
        let stored_def = catalogue
            .resolve("equipment:MyHeater:stored")
            .expect("the stock declaration is catalogued");
        assert_eq!(
            stored_def.kind,
            TelemetryField::stock_kwh("stored", "stored energy").kind
        );
        assert_eq!(stored_def.description, "stored energy");
        let schema = build_schema(&catalogue, 0, false);
        let mode = schema
            .field_with_name("equipment:MyHeater:mode")
            .expect("the enum column is in the schema");
        assert_eq!(
            mode.metadata().get("enum_labels").map(String::as_str),
            Some("3"),
            "the field's enum label count reaches the schema metadata"
        );
        let stored = schema
            .field_with_name("equipment:MyHeater:stored")
            .expect("the quantity column is in the schema");
        assert_eq!(
            stored.metadata().get("across_homes").map(String::as_str),
            Some("sum"),
            "the field's across-homes rule reaches the schema metadata"
        );
    }

    #[test]
    fn host_declared_column_resolves_under_a_named_selection() {
        let input = catalogue_input(vec![host_equipment(
            "MyHeater",
            1,
            None,
            true,
            declared_fields(),
        )]);
        let catalogue = build_catalogue(&input).expect("the host catalogue builds");
        let resolved = crate::resolve_selection(
            &hares_input::Selection::Named(vec!["equipment:MyHeater:heat_power".to_string()]),
            &catalogue,
        )
        .expect("the host column resolves by name");
        assert_eq!(resolved, vec!["equipment:MyHeater:heat_power"]);
    }

    #[test]
    fn built_in_equipment_emits_no_host_declared_columns() {
        let input = catalogue_input(vec![host_equipment(
            "MyHeater",
            1,
            None,
            false,
            declared_fields(),
        )]);
        let catalogue = build_catalogue(&input).expect("the built-in catalogue builds");
        assert!(
            catalogue.resolve("equipment:MyHeater:heat_power").is_none(),
            "equipment that does not opt in emits no per-instance declared columns"
        );
        assert!(
            catalogue
                .variables()
                .iter()
                .all(|v| !v.name.starts_with("equipment:")),
            "no built-in catalogue variable lives in the host namespace"
        );
    }

    #[test]
    fn duplicate_host_declared_field_names_fail_closed() {
        // One host equipment declaring the same field name twice produces
        // the same `equipment:{instance}:{field}` column twice; the
        // catalogue refuses rather than silently dropping one.
        let input = catalogue_input(vec![host_equipment(
            "MyHeater",
            1,
            None,
            true,
            vec![
                field(
                    "heat_power",
                    Unit::Watt,
                    VariableKind::Power,
                    Aggregation::Mean,
                    Sampling::IntervalMean,
                    false,
                ),
                field(
                    "heat_power",
                    Unit::Watt,
                    VariableKind::Power,
                    Aggregation::Mean,
                    Sampling::IntervalMean,
                    false,
                ),
            ],
        )]);
        let err = build_catalogue(&input).expect_err("a duplicate host column name is refused");
        assert!(
            matches!(err, CatalogueError::DuplicateName { ref name, .. } if name == "equipment:MyHeater:heat_power"),
            "the error names the colliding host column: {err}"
        );
    }

    #[test]
    fn host_static_columns_validate_against_their_own_declaration() {
        let mut equipment = host_equipment(
            "EV",
            1,
            None,
            true,
            vec![TelemetryField::ratio(
                "connection_state",
                "contradicts the static enum declaration",
            )],
        );
        equipment.end_use = EndUse::EV;

        let err = build_catalogue(&catalogue_input(vec![equipment]))
            .expect_err("the host declaration contradicts its static EV column");
        assert!(
            matches!(err, CatalogueError::DeclarationConflict { ref key, .. } if key == "connection_state"),
            "the error names the contradicted key: {err}"
        );
        let message = err.to_string();
        assert!(
            message.contains("EV Connection State (-)") && message.contains("equipment:1 (EV)"),
            "the error names the static column and its host: {message}"
        );
    }

    #[test]
    fn host_field_named_like_an_aggregate_stays_namespaced() {
        // The `equipment:` prefix keeps the host namespace disjoint from
        // the reserved aggregate namespace, so a field named like an
        // aggregate cannot take over the aggregate column.
        let input = catalogue_input(vec![host_equipment(
            "MyHeater",
            1,
            None,
            true,
            vec![field(
                "Total Electric Power (kW)",
                Unit::Kilowatt,
                VariableKind::Power,
                Aggregation::Mean,
                Sampling::IntervalMean,
                false,
            )],
        )]);
        let catalogue = build_catalogue(&input).expect("the namespaced host column builds");
        assert!(
            catalogue
                .resolve("equipment:MyHeater:Total Electric Power (kW)")
                .is_some(),
            "the reserved-looking field name is namespaced, not reserved"
        );
    }

    #[test]
    fn dual_mode_hvac_emits_both_end_use_aggregates_and_the_verbosity_nine_zone_columns() {
        let dual = CatalogueEquipment {
            name: "Multi Head Mini Split".to_string(),
            instance_name: Some("Multi Head Mini Split".to_string()),
            id: EquipmentId(1),
            fuel: FuelType::Electric,
            end_use: EndUse::HVAC_HEATING,
            declared_end_uses: vec![EndUse::HVAC_HEATING, EndUse::HVAC_COOLING],
            is_dual_mode_hvac: true,
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry: Vec::new(),
            has_integrated_dc_pv: false,
            publishes_declared_telemetry_columns: false,
        };
        let mut input = catalogue_input(vec![dual]);
        input.zones = vec![
            (hares_types::ZoneId(1), "Living".to_string()),
            (hares_types::ZoneId(2), "Bedroom".to_string()),
        ];
        input.multi_zone = true;
        let catalogue = build_catalogue(&input).expect("the dual-mode catalogue builds");
        assert!(
            catalogue
                .resolve("HVAC Heating End Use Electric Power (kW)")
                .is_some(),
            "the heating aggregate is emitted for the dual-mode unit"
        );
        assert!(
            catalogue
                .resolve("HVAC Cooling End Use Electric Power (kW)")
                .is_some(),
            "the cooling aggregate is emitted for the dual-mode unit"
        );
        assert_eq!(
            catalogue.equipment_end_uses(),
            &[("Multi Head Mini Split".to_string(), EndUse::HVAC_HEATING)],
            "the primary one-per-equipment view stays compatible"
        );
        assert_eq!(
            catalogue.equipment_declared_end_uses(),
            &[
                ("Multi Head Mini Split".to_string(), EndUse::HVAC_HEATING),
                ("Multi Head Mini Split".to_string(), EndUse::HVAC_COOLING),
            ],
            "the declared view exposes both heating and cooling once each"
        );

        let verbosity8 = build_schema(&catalogue, 8, false);
        let verbosity9 = build_schema(&catalogue, 9, false);
        let names8: Vec<&str> = verbosity8
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        let names9: Vec<&str> = verbosity9
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        for label in ["Living", "Bedroom"] {
            for prefix in [
                "Multi-Head HVAC Electric Power - ",
                "Multi-Head Unmet Heating - ",
                "Multi-Head Unmet Cooling - ",
            ] {
                let name = format!("{prefix}{label} (W)");
                assert!(
                    !names8.contains(&name.as_str()),
                    "verbosity 8 must not carry {name}"
                );
                assert!(
                    names9.contains(&name.as_str()),
                    "verbosity 9 must carry {name}"
                );
            }
        }

        // Without a dual-mode unit the three columns never appear.
        let mut single_input = catalogue_input(vec![CatalogueEquipment {
            name: "Gas Furnace".to_string(),
            instance_name: None,
            id: EquipmentId(2),
            fuel: FuelType::Gas,
            end_use: EndUse::HVAC_HEATING,
            declared_end_uses: vec![EndUse::HVAC_HEATING],
            is_dual_mode_hvac: false,
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry: Vec::new(),
            has_integrated_dc_pv: false,
            publishes_declared_telemetry_columns: false,
        }]);
        single_input.zones = vec![(hares_types::ZoneId(1), "Living".to_string())];
        single_input.multi_zone = true;
        let single = build_catalogue(&single_input).expect("the single-head catalogue builds");
        let single_names: Vec<String> = build_schema(&single, 9, false)
            .fields()
            .iter()
            .map(|field| field.name().to_string())
            .collect();
        assert!(
            !single_names
                .iter()
                .any(|name| name.starts_with("Multi-Head ")),
            "a roster without dual-mode equipment emits no multi-head columns: {single_names:?}"
        );
        assert!(
            single
                .resolve("HVAC Cooling End Use Electric Power (kW)")
                .is_none(),
            "a single-end-use furnace emits only its own aggregate"
        );
    }

    #[test]
    fn configured_speed_labels_reach_the_core_speed_column() {
        let labels: Arc<[Arc<str>]> = (0..6)
            .map(|index| Arc::<str>::from(index.to_string()))
            .collect();
        let dual = CatalogueEquipment {
            name: "Multi Head Mini Split".to_string(),
            instance_name: Some("Multi Head Mini Split".to_string()),
            id: EquipmentId(1),
            fuel: FuelType::Electric,
            end_use: EndUse::HVAC_HEATING,
            declared_end_uses: vec![EndUse::HVAC_HEATING, EndUse::HVAC_COOLING],
            is_dual_mode_hvac: true,
            core_capabilities: CoreCapabilities::HAS_SPEED,
            telemetry: vec![TelemetryField {
                name: Cow::Borrowed("speed_index"),
                unit: Unit::Code,
                kind: VariableKind::Enum {
                    labels: EnumLabels::Runtime(labels),
                },
                aggregation: Aggregation::Mode,
                sampling: Sampling::InstantAtEnd,
                nullable: true,
                description: Cow::Borrowed("Selected compressor speed stage"),
            }],
            has_integrated_dc_pv: false,
            publishes_declared_telemetry_columns: false,
        };
        let catalogue = build_catalogue(&catalogue_input(vec![dual]))
            .expect("a custom six-stage ladder builds");
        let speed = catalogue
            .resolve("Multi Head Mini Split Speed (-)")
            .expect("the core speed column is emitted");
        let VariableKind::Enum { labels } = &speed.kind else {
            panic!("speed must stay enumerated")
        };
        assert_eq!(labels.get(5), Some("5"));
    }

    #[test]
    fn legacy_hvac_core_speed_column_preserves_five_speed_labels() {
        let legacy = CatalogueEquipment {
            name: "ASHP Heater".to_string(),
            instance_name: Some("ASHP Heater".to_string()),
            id: EquipmentId(1),
            fuel: FuelType::Electric,
            end_use: EndUse::HVAC_HEATING,
            declared_end_uses: vec![EndUse::HVAC_HEATING],
            is_dual_mode_hvac: false,
            core_capabilities: CoreCapabilities::HAS_SPEED,
            telemetry: vec![TelemetryField {
                name: Cow::Borrowed("speed_index"),
                unit: Unit::Code,
                kind: VariableKind::Enum {
                    labels: EnumLabels::Static(&["0", "1", "2", "3"]),
                },
                aggregation: Aggregation::Mode,
                sampling: Sampling::InstantAtEnd,
                nullable: true,
                description: Cow::Borrowed("Selected compressor speed stage"),
            }],
            has_integrated_dc_pv: false,
            publishes_declared_telemetry_columns: false,
        };
        let catalogue = build_catalogue(&catalogue_input(vec![legacy]))
            .expect("legacy ASHP Heater catalogue builds");
        let speed = catalogue
            .resolve("ASHP Heater Speed (-)")
            .expect("legacy speed column emitted");
        let VariableKind::Enum { labels } = &speed.kind else {
            panic!("speed must stay enumerated")
        };
        let actual: Vec<&str> = (0..labels.len()).filter_map(|i| labels.get(i)).collect();
        assert_eq!(
            actual,
            vec!["0", "1", "2", "3", "4"],
            "legacy HVAC Speed (-) must retain its five-label compatibility contract"
        );
    }
}
