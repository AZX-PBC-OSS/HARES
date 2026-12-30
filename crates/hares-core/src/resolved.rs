//! The resolved-parameter read-back: the model the physics actually uses,
//! computed at assembly, after defaults, autosizing and overrides and
//! before warm-up, and read back through [`crate::Dwelling::resolved_model`]
//! and `DwellingBlueprint::validate` (the runtime-memory ledger's read-back
//! entry). SI units throughout the parameter values. Live roster changes
//! keep the equipment entries aligned. Live DER and HVAC controller updates,
//! runtime priority dispatch, and checkpoint/fleet restores refresh the
//! affected live metadata without moving assembly-time parameters;
//! replacement rebuilds the equipment's whole entry.

use chrono::NaiveDateTime;
use hares_envelope::NaturalVentilationConfig;
use hares_envelope::boundary_rc::{
    BoundaryDiagnostic, BoundaryInput, ExteriorTarget, RCPath, cut_same_zone_fin,
    plan_material_layers,
};
use hares_equipment::Equipment;
use hares_input::hpxml::BoundaryType;
use hares_input::hpxml::ZoneType;
use hares_input::{SetpointSource, SiteLocation};
use hares_physics::natural_ventilation::OpeningSpec;
use hares_types::{
    ElectricalService, EndUse, EquipmentId, HaresError, ResolvedHvacController, ResolvedParameter,
    Warning, ZoneId,
};

/// The live DER grid-code read-back a [`ResolvedEquipment`] carries, so a
/// caller reading [`ResolvedEquipment::der_1547`] does not need to import
/// `hares-equipment` directly.
pub use hares_equipment::ResolvedDer1547;

/// The envelope LUT provenance types a [`ResolvedBoundary::lut`] carries, so a
/// caller reads a boundary's selected construction through [`crate::resolved`]
/// without depending on `hares-input` directly. These are exactly the types
/// reachable from [`EnvelopeLutProvenance`]: the row reference, the selection,
/// the per-filter outcome, and the filter column.
pub use hares_input::{
    EnvelopeLutProvenance, FilterOutcome, LutFilterColumn, LutRowRef, RowSelection,
};

/// The effective physics profile and interior-exchange models the built
/// solver actually runs, read back from its assembled metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedPhysics {
    /// The effective physics identity: persisted profile or experimental
    /// ScriptF arm.
    pub profile: ResolvedPhysicsProfile,
    /// The effective interior longwave model.
    pub interior_longwave: InteriorLongwaveModel,
    /// The effective interior convection model.
    pub interior_convection: InteriorConvectionModel,
    /// The effective window interior-convection model.
    pub window_interior_convection: WindowInteriorConvectionModel,
}

/// The effective physics identity: the persisted two-value profile, or the
/// readback-only experimental ScriptF identity for the residual-attribution
/// construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedPhysicsProfile {
    Accurate,
    Fast,
    ExperimentalScriptF,
}

impl ResolvedPhysicsProfile {
    /// The stable token the read-back records.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Accurate => "accurate",
            Self::Fast => "fast",
            Self::ExperimentalScriptF => "experimental_script_f",
        }
    }
}

/// The effective interior longwave model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteriorLongwaveModel {
    /// Exact-T^4 StarMesh enclosure correction over an emitted multi-face
    /// enclosure.
    StarMeshExactT4,
    /// The baked 293.15 K linearised StarMesh conductance.
    StarMeshLinearized293K,
    /// The experimental ScriptF per-step radiosity arm.
    ScriptFExperimental,
}

impl InteriorLongwaveModel {
    /// The stable token the read-back records.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::StarMeshExactT4 => "star_mesh_exact_t4",
            Self::StarMeshLinearized293K => "star_mesh_linearized_293k",
            Self::ScriptFExperimental => "script_f_experimental",
        }
    }
}

/// The effective interior convection model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteriorConvectionModel {
    /// The per-step two-sided TARP projection.
    TarpPerStep,
    /// The frozen ASHRAE Simple orientation films baked into the A-matrix.
    AshraeSimpleFrozen,
}

impl InteriorConvectionModel {
    /// The stable token the read-back records.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::TarpPerStep => "tarp_per_step",
            Self::AshraeSimpleFrozen => "ashrae_simple_frozen",
        }
    }
}

/// The effective window interior-convection model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowInteriorConvectionModel {
    /// Dynamic ISO 15099 interior window convection.
    Iso15099,
    /// The static U-factor decomposition film.
    StaticUFactorFilm,
}

impl WindowInteriorConvectionModel {
    /// The stable token the read-back records.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Iso15099 => "iso_15099",
            Self::StaticUFactorFilm => "static_u_factor_film",
        }
    }
}

/// The envelope half of the read-back, computed where the RC network is
/// assembled (`build_default_solvers`) and carried to the dwelling's
/// assembly, which adds the equipment's half.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEnvelope {
    pub boundaries: Vec<ResolvedBoundary>,
    pub windows: Vec<ResolvedWindow>,
}

/// The parameters the physics actually uses, per equipment (the built
/// equipment's own resolved values, the active setpoint sources the
/// schedule resolution stamped on its spec, and the end use the equipment
/// declares), the assembled envelope, the resolved AFN natural-ventilation
/// openings and their geometry provenance, the resolved site and clock, and
/// the assembly's construction-time warnings as caller-readable values.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedModel {
    /// The live electrical service the dwelling and its equipment use. Set at
    /// assembly from the blueprint's resolution and refreshed by
    /// [`crate::Dwelling::set_electrical_service`] and
    /// [`crate::Dwelling::upgrade_panel`], so it always matches
    /// [`crate::Dwelling::electrical_service`].
    pub electrical_service: ElectricalService,
    pub equipment: Vec<ResolvedEquipment>,
    /// The dwelling's thermal zones, sorted by ascending [`ZoneId`]: the
    /// canonical name, the conditioned classification, the assembled volume
    /// and the resolved floor area the physics read. The zone list is fixed
    /// at assembly, so every later read-back (the telemetry snapshot, the
    /// observation plan, the Python read-backs) reads the same zones.
    pub zones: Vec<ResolvedZone>,
    pub boundaries: Vec<ResolvedBoundary>,
    pub windows: Vec<ResolvedWindow>,
    pub infiltration: ResolvedInfiltration,
    /// Every configured inter-zone doorway with its resolved design-day
    /// sizing open fraction, in configuration order. `0.0` is a closed
    /// (room-isolated) opening; a positive value is open during sizing.
    pub doorways: Vec<ResolvedDoorway>,
    /// The resolved AFN natural-ventilation configuration and per-aperture
    /// geometry/provenance, or `None` when the dwelling has no operable
    /// windows.
    pub natural_ventilation: Option<ResolvedNaturalVentilation>,
    /// The effective physics profile and interior-exchange models the built
    /// solver uses, from the plan validation and the built solver metadata.
    pub physics: ResolvedPhysics,
    pub site: SiteLocation,
    /// The run's horizon and clock, so a caller can check a table's row
    /// count against the engine.
    pub clock: ResolvedClock,
    /// The construction- and assembly-time warnings collected up through
    /// actor registration, in report order: the caller-readable channel
    /// `DwellingBlueprint::validate` and `Dwelling::resolved_model` carry,
    /// as `hares_types`' warning contract requires (a log line is never
    /// the only signal). Immutable after assembly: the dwelling's own
    /// drain ([`crate::Dwelling::take_warnings`]) and run record each retain up to
    /// [`crate::dwelling::WarningLog::CAPACITY`] entries (further warnings
    /// are counted, not stored), and warm-up and stepping never touch this
    /// snapshot.
    pub warnings: Vec<Warning>,
}

/// The run's clock at assembly: the first step's local standard time, the
/// site offset it is labelled at, the step, and the simulated step count
/// of the configured horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedClock {
    /// The first step's local standard time (the fixed-offset clock's own
    /// wall clock; DST never moves it).
    pub start: NaiveDateTime,
    /// The site's standard-time offset from UTC, in seconds.
    pub utc_offset_s: i32,
    /// The step, in seconds.
    pub time_res_s: u32,
    /// The simulated step count: the configured duration's whole steps.
    pub steps: u64,
}

/// One assembled thermal zone: the canonical display name, the parsed
/// zone type with its conditioned classification, the volume the
/// environment assembled and validated, and the floor area after HPXML
/// geometry resolution (`None` when none is declared or derived).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedZone {
    pub id: ZoneId,
    /// The canonical display name: `"Indoor"` for the lowest-id zone,
    /// `"Zone<id>"` for every other. One naming rule shared with the
    /// telemetry snapshot and the observation plan.
    pub name: String,
    pub zone_type: ZoneType,
    pub is_conditioned: bool,
    /// The zone air volume the physics integrates (m^3), the value the
    /// environment assembled and validated as positive and finite.
    pub volume_m3: f64,
    /// The resolved floor area (m^2), or `None` when HPXML geometry
    /// resolution neither declares nor derives one.
    pub floor_area_m2: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEquipment {
    pub name: String,
    pub id: EquipmentId,
    pub end_use: EndUse,
    /// The equipment's resolved parameters. A live DER update or checkpoint
    /// restore never moves these; the DER metadata below is refreshed instead.
    /// Equipment replacement rebuilds them from the replacement.
    pub parameters: Vec<ResolvedParameter>,
    /// The active heating-side setpoint source, copied from the spec the
    /// schedule resolution stamped (`SetpointSource`, the inputs ledger's
    /// setpoint-source rule).
    pub heating_setpoint: Option<SetpointSource>,
    /// The active cooling-side setpoint source.
    pub cooling_setpoint: Option<SetpointSource>,
    /// The live inverter or EVSE apparent-power rating in VA for PV, battery,
    /// and EV equipment (including unidirectional EVs, which always report
    /// their live `charger_capacity_va`), or `None` for all other equipment.
    /// This field is not a DER export-capability sentinel; check `der_1547`
    /// for whether a grid-code layer is configured.
    pub inverter_capacity_va: Option<f64>,
    /// The DER's live grid-code configuration and effective voltage-response
    /// curves, or `None` for equipment with no configured grid-code layer.
    pub der_1547: Option<ResolvedDer1547>,
    /// The live HVAC controller metadata and configured switching band, or
    /// `None` for equipment that is not a thermostat-owning HVAC unit.
    pub hvac_controller: Option<ResolvedHvacController>,
}

impl ResolvedEquipment {
    /// Assembles one equipment's read-back entry, deriving its live DER
    /// metadata from the equipment itself.
    pub(crate) fn from_equipment(
        eq: &dyn Equipment,
        heating_setpoint: Option<SetpointSource>,
        cooling_setpoint: Option<SetpointSource>,
    ) -> Self {
        let desc = eq.descriptor();
        Self {
            name: desc.name.clone(),
            id: desc.id,
            end_use: desc.end_use.clone(),
            parameters: eq.resolved_parameters(),
            heating_setpoint,
            cooling_setpoint,
            inverter_capacity_va: eq.inverter_capacity_va(),
            der_1547: eq.resolved_der(),
            hvac_controller: eq.hvac_controller(),
        }
    }

    /// Rebuilds a replaced equipment's entry. A previous spec's setpoint
    /// source survives only when the replacement reuses its name and serves
    /// the same thermostat axis.
    pub(crate) fn from_replacement(eq: &dyn Equipment, previous: Option<&Self>) -> Self {
        let same_name = previous.is_some_and(|entry| entry.name == eq.descriptor().name);
        let thermostat_axes = eq.thermostat_axes();
        let heating_setpoint = if same_name
            && thermostat_axes.is_some_and(|axes| axes.serves(hares_types::ThermostatAxis::Heating))
        {
            previous.and_then(|entry| entry.heating_setpoint.clone())
        } else {
            None
        };
        let cooling_setpoint = if same_name
            && thermostat_axes.is_some_and(|axes| axes.serves(hares_types::ThermostatAxis::Cooling))
        {
            previous.and_then(|entry| entry.cooling_setpoint.clone())
        } else {
            None
        };
        Self::from_equipment(eq, heating_setpoint, cooling_setpoint)
    }
}

/// The live equipment metadata captured from one equipment so a Phase-2
/// restore commit can assign it without calling into the equipment or
/// allocating.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ResolvedEquipmentLive {
    pub(crate) inverter_capacity_va: Option<f64>,
    pub(crate) der_1547: Option<ResolvedDer1547>,
    pub(crate) hvac_controller: Option<ResolvedHvacController>,
}

impl ResolvedEquipmentLive {
    pub(crate) fn capture(eq: &dyn Equipment) -> Self {
        Self {
            inverter_capacity_va: eq.inverter_capacity_va(),
            der_1547: eq.resolved_der(),
            hvac_controller: eq.hvac_controller(),
        }
    }

    pub(crate) fn differs_from(&self, entry: &ResolvedEquipment) -> bool {
        self.inverter_capacity_va.map(f64::to_bits) != entry.inverter_capacity_va.map(f64::to_bits)
            || self.der_1547 != entry.der_1547
            || self.hvac_controller != entry.hvac_controller
    }

    pub(crate) fn apply(self, entry: &mut ResolvedEquipment) {
        entry.inverter_capacity_va = self.inverter_capacity_va;
        entry.der_1547 = self.der_1547;
        entry.hvac_controller = self.hvac_controller;
    }
}

/// Where a boundary's resistance came from: the winner of the opaque-R
/// precedence (the numeric-fixes ledger's opaque-R precedence entry). A
/// declared assembly R-value (`AssemblyEffectiveRValue` or `RValue`) sets
/// the matched LUT row's layer resistances when the boundary takes the
/// LUT path, or the fallback's single resistor when it does not; the LUT
/// row's own construction R wins only where nothing is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RValueSource {
    /// The declared assembly R-value set the resistance: over the matched
    /// LUT row's layer distribution (scaled by `k`, the row's capacitances
    /// kept), or as the fallback's single resistor on a LUT miss.
    DeclaredAssemblyR,
    /// The matched LUT row's own construction R: nothing declared, the
    /// row's layers as they stand (OCHRE's behavior).
    LutRowR,
    /// The boundary's explicit material layers.
    MaterialLayers,
    /// The single-resistor fallback with nothing declared: the
    /// `NominalRValue` layer sum, else the default R, after a LUT miss.
    FallbackR,
    /// The ISO 13370 reduced annual-harmonic slab ground model: the
    /// `R_fictitious + R_floor + R_si` zone-to-ground resistance a slab
    /// reports. No declared R drives it.
    SlabIso13370,
    /// The ISO 13370 below-grade foundation wall ground model: the
    /// `R_fictitious + R_wall + R_si` zone-to-ground resistance a
    /// ground-coupled foundation wall reports. No declared R drives it.
    FoundationWallIso13370,
    /// A Kiva-coupled slab's real construction layers (concrete, carpet, and
    /// whole-slab insulation) driving a 2D Kiva ground domain.
    KivaSlab,
    /// A Kiva-coupled below-grade foundation wall's real construction layers
    /// (structure, finish, and insulation) driving a 2D Kiva ground domain.
    KivaFoundationWall,
}

impl RValueSource {
    /// The provenance label: the winning source, in the form the Python
    /// read-back records.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::DeclaredAssemblyR => "declared assembly R",
            Self::LutRowR => "LUT row",
            Self::MaterialLayers => "material layers",
            Self::FallbackR => "fallback R",
            Self::SlabIso13370 => "ISO 13370 slab",
            Self::FoundationWallIso13370 => "ISO 13370 foundation wall",
            Self::KivaSlab => "Kiva 2D slab",
            Self::KivaFoundationWall => "Kiva 2D foundation wall",
        }
    }
}

/// One assembled boundary: the physical layer-series resistance plus films,
/// the films that make up part of it, the network's full-stack capacitance,
/// and the kept layers' own resistances and capacitances (per area), outside
/// to inside. A same-zone fin's series runs from its zero-flux plane to its
/// inside face; its node-centred wiring omits the cut surface's opening stub.
/// Kiva-coupled slabs and below-grade foundation walls report their real
/// construction layers; their soil heat flow lives in the coupled 2D ground
/// domain.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedBoundary {
    pub id: String,
    pub kind: BoundaryType,
    pub area_m2: f64,
    /// Assembly R, films included: the physical kept-layer series. For a
    /// same-zone fin this runs from the zero-flux plane to the inside face.
    pub r_effective_m2k_w: f64,
    /// Interior plus exterior film resistance (the exterior film zero
    /// where the assembly applies none). With the reported layers this sums
    /// to [`r_effective_m2k_w`](Self::r_effective_m2k_w), except for a legacy
    /// ISO ground boundary's zone-to-ground total with no layer list.
    pub films_m2k_w: f64,
    /// The boundary's full-stack thermal capacitance, including layers
    /// outside a same-zone adiabatic cut (matching
    /// [`BoundaryDiagnostic::capacitance_j_k`]), not only the sum of the
    /// kept `layers`.
    pub c_j_k: f64,
    /// Whether the boundary faces no outside: the parser's same-zone
    /// surfaces (the interior partition wall, the furniture mass), whose
    /// construction the network keeps as a dead-end fin from the adiabatic
    /// zero-flux plane to the inside face. The effective R follows that cut.
    pub same_zone: bool,
    /// The winning source of the boundary's resistance (the opaque-R
    /// precedence): the declared assembly R-value, the LUT row's own
    /// construction R, the explicit material layers, the fallback, or the
    /// Kiva 2D slab or below-grade foundation wall construction stack.
    pub r_source: RValueSource,
    /// The RC construction path the assembled network used. Material layers
    /// take the diurnal split, plus the band-limited reduction for two-faced
    /// boundaries; two-faced precomputed LUT layers retain their supplied
    /// discretization.
    pub rc_path: RCPath,
    pub layers: Vec<ResolvedLayer>,
    /// The selected envelope LUT row's full provenance: the row identity,
    /// how it was chosen, and what each supplied filter did. `None` when
    /// the boundary selected no LUT row (fenestration, slab, explicit
    /// material layers, an absent LUT, or a relaxed unknown/unresolved
    /// boundary-name fallback). Relaxed filter misses, ambiguity, and
    /// high-R minimal fallbacks still select a row and carry populated
    /// provenance.
    pub lut: Option<EnvelopeLutProvenance>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLayer {
    pub r_m2k_w: f64,
    /// Per-area capacitance.
    pub c_j_m2k: f64,
}

/// One configured inter-zone doorway's resolved design-day sizing state.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedDoorway {
    pub connection_id: String,
    pub zone_a: ZoneId,
    pub zone_b: ZoneId,
    /// The open fraction held during design-day autosizing, in `[0, 1]`.
    pub sizing_open_fraction: f64,
}

/// One window's resolved glazing properties: the effective SHGC and
/// U-factor the solar and conduction models use (the shading coefficients
/// applied), not the raw HPXML declarations.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedWindow {
    pub id: String,
    pub area_m2: f64,
    pub u_w_m2k: f64,
    pub shgc: f64,
    /// The effective geometric overhang the solar, autosizing and exterior
    /// longwave models applied, or `None` when the window is unshaded. A
    /// skylight or a non-vertical window is always `None`.
    pub overhang: Option<ResolvedOverhang>,
}

/// One window's resolved geometric overhang: the effective geometry the
/// physics used, in SI units. The sky-dome factor is the window's exact 2D
/// diffuse view factor the exterior LWR correction scales by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedOverhang {
    /// The overhang depth in front of the window, in metres.
    pub depth_m: f64,
    /// The overhang underside height above the window head, in metres.
    pub top_offset_m: f64,
    /// The vertical window height, in metres.
    pub height_m: f64,
    /// The sky-dome diffuse view factor in `(0, 1]`.
    pub sky_dome_factor: f64,
}

/// The dwelling's infiltration inputs as the assembly resolved them: the
/// blower-door ACH50, the effective leakage area (SI), or the constant
/// rate the synthetic inputs fix.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedInfiltration {
    pub ach50: Option<f64>,
    pub ela_m2: Option<f64>,
    pub constant_ach: Option<f64>,
    /// The infiltration height the AIM-2 model runs at, in metres, when the
    /// model runs: the declared `<InfiltrationHeight>`, else the
    /// OpenStudio-HPXML estimate (the defaults code the infiltration
    /// default entry ports). `None` when the run takes no AIM-2 path (a
    /// constant ACH, or no infiltration measurement).
    pub height_m: Option<f64>,
    /// The flue-or-chimney flag the AIM-2 model runs at: the declared
    /// `<HasFlueOrChimneyInConditionedSpace>`, else the OpenStudio-HPXML
    /// rule over the resolved heating systems and water heaters. `None`
    /// when the run takes no AIM-2 path.
    pub has_flue: Option<bool>,
    /// The shielding class the infiltration methods read: the declared
    /// `<ShieldingofHome>`, else the facility type's default; `None` when
    /// the resolution never had what it needs (no method read one).
    pub shielding: Option<hares_physics::infiltration::ShieldingClass>,
}

/// The resolved natural-ventilation read-back: the control policy the
/// physics received plus, per aperture, the geometry it was built from and
/// where that geometry came from. Read through [`ResolvedModel::natural_ventilation`],
/// which is `None` when the dwelling has no operable windows and no explicit
/// `no_vent` override.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedNaturalVentilation {
    /// The resolved control mode.
    pub mode: hares_input::NaturalVentilationMode,
    /// Whether an active indoor space-conditioning unit closes the windows.
    pub close_on_hvac: bool,
    /// Terrain class driving the local wind profile.
    pub terrain: hares_physics::infiltration::TerrainClass,
    /// Runtime fraction of each aperture's openable area that is open.
    pub open_fraction: f64,
    /// Comfort base temperature [°C], `Some` only in `automatic_comfort`.
    pub t_base_c: Option<f64>,
    /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
    /// suppressed, when the policy declares one.
    pub max_outdoor_humidity_ratio: Option<f64>,
    /// Outdoor temperature below which flow is suppressed, when declared.
    pub min_outdoor_temp_c: Option<f64>,
    /// Outdoor temperature above which flow is suppressed, when declared.
    pub max_outdoor_temp_c: Option<f64>,
    /// Air-change cap [1/h] applied outside the pressure solve.
    pub max_ach: f64,
    /// The stateless schedule's kind name, or `None` when the policy reads
    /// no schedule.
    pub schedule_kind: Option<&'static str>,
    /// The resolved apertures, one per operable window and storey band.
    pub openings: Vec<ResolvedOpening>,
}

/// One resolved AFN aperture: the geometry the pressure solve reads, plus the
/// provenance of its height and side ratio so a caller can tell a declared
/// value from a resolved default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedOpening {
    /// Azimuth of the outward facade normal, degrees clockwise from North.
    pub azimuth_deg: f64,
    /// Full openable area of the aperture [m^2] (sash area before the runtime
    /// open fraction).
    pub openable_area_m2: f64,
    /// Vertical height of the aperture, in metres.
    pub height_m: f64,
    /// Where the aperture height came from.
    pub height_source: WindowHeightSource,
    /// Elevation of the aperture sill above the zone reference, in metres.
    pub z_bot_m: f64,
    /// Facade width over adjacent wall width, used for the pressure
    /// coefficient.
    pub side_ratio: f64,
    /// Where the pressure-coefficient side ratio came from.
    pub side_ratio_source: SideRatioSource,
    /// Aperture discharge coefficient.
    pub discharge_coefficient: f64,
}

/// Where a resolved aperture's height came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowHeightSource {
    /// The window's declared overhang distances
    /// (`DistanceToBottomOfWindow - DistanceToTopOfWindow`).
    Overhang,
    /// An explicit aperture height supplied directly by configuration (for
    /// example, a synthetic TOML window's `height_m`).
    Configured,
    /// The OpenStudio-HPXML 4 ft default when the window declared no usable
    /// aperture height.
    Default,
}

impl WindowHeightSource {
    /// The provenance label the Python read-back records.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overhang => "overhang",
            Self::Configured => "configured",
            Self::Default => "default",
        }
    }
}

/// Where a resolved aperture's pressure-coefficient side ratio came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideRatioSource {
    /// The gross exterior conditioned wall-area ratio between the facade and
    /// its wider orthogonal side.
    GrossWallArea,
    /// The neutral `S = 1` fallback when the facade or orthogonal wall
    /// geometry was unavailable.
    Fallback,
}

impl SideRatioSource {
    /// The provenance label the Python read-back records.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::GrossWallArea => "gross_wall_area",
            Self::Fallback => "fallback",
        }
    }
}

/// One assembled aperture: the physics [`OpeningSpec`] the solver builds,
/// paired with the provenance the solver builder resolved from the dwelling's
/// window and wall geometry. The read-back reads the numeric geometry from the
/// assembled [`NaturalVentilationConfig`] and the provenance from here, so
/// neither surface re-derives it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AssembledOpening {
    pub spec: OpeningSpec,
    pub height_source: WindowHeightSource,
    pub side_ratio_source: SideRatioSource,
}

/// The natural-ventilation read-back from the assembled config: the scalar
/// configuration and per-aperture geometry the physics received, paired with
/// the assembly's provenance. `assembled` is built from the same apertures as
/// `config.openings` in one pass, so the two are index-aligned.
pub(crate) fn resolved_natural_ventilation(
    config: &NaturalVentilationConfig,
    assembled: &[AssembledOpening],
) -> ResolvedNaturalVentilation {
    debug_assert_eq!(
        config.openings.len(),
        assembled.len(),
        "the read-back's provenance must align with the assembled apertures"
    );
    let openings = config
        .openings
        .iter()
        .zip(assembled)
        .map(|(spec, provenance)| ResolvedOpening {
            azimuth_deg: spec.azimuth_deg,
            openable_area_m2: spec.openable_area_m2,
            height_m: spec.height_m,
            height_source: provenance.height_source,
            z_bot_m: spec.z_bot_m,
            side_ratio: spec.side_ratio,
            side_ratio_source: provenance.side_ratio_source,
            discharge_coefficient: spec.discharge_coefficient,
        })
        .collect();
    ResolvedNaturalVentilation {
        mode: natural_ventilation_mode(&config.policy),
        close_on_hvac: config.close_on_hvac,
        terrain: config.terrain,
        open_fraction: config.open_fraction,
        t_base_c: config.policy.t_base_c(),
        max_outdoor_humidity_ratio: config.policy.max_outdoor_humidity_ratio(),
        min_outdoor_temp_c: config.policy.min_outdoor_temp_c(),
        max_outdoor_temp_c: config.policy.max_outdoor_temp_c(),
        max_ach: config.max_ach,
        schedule_kind: config
            .policy
            .schedule()
            .map(hares_types::ScheduleSource::kind_name),
        openings,
    }
}

/// The resolved mode of an assembled control policy. The envelope owns the
/// typed policy; the read-back reports the input layer's mode enum.
fn natural_ventilation_mode(
    policy: &hares_envelope::NaturalVentilationPolicy,
) -> hares_input::NaturalVentilationMode {
    use hares_envelope::NaturalVentilationPolicy;
    match policy {
        NaturalVentilationPolicy::AutomaticComfort { .. } => {
            hares_input::NaturalVentilationMode::AutomaticComfort
        }
        NaturalVentilationPolicy::Scheduled { .. } => {
            hares_input::NaturalVentilationMode::Scheduled
        }
        NaturalVentilationPolicy::ForcedOpen { .. } => {
            hares_input::NaturalVentilationMode::ForcedOpen
        }
        NaturalVentilationPolicy::NoVent => hares_input::NaturalVentilationMode::NoVent,
    }
}

/// The AIM-2 model's evaluated defaults, recorded as the solver built them:
/// the height the coefficients ran at and the flue flag they ran with, the
/// declared inputs when given and the OpenStudio-HPXML rules' outcomes
/// otherwise, with the shielding class every infiltration method read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aim2Defaults {
    pub height_m: f64,
    pub has_flue: bool,
    pub shielding: hares_physics::infiltration::ShieldingClass,
}

/// The envelope half of the read-back, from the assembled RC network: the
/// boundary inputs (the layers as fed to assembly), the RC diagnostics
/// (the effective R and C the network reports) and the thermal config's
/// resolved window properties keyed by surface id (the boundary index)
/// with the ids in the config's sorted order.
pub(crate) fn resolved_envelope(
    building: &hares_input::hpxml::Building,
    boundary_inputs: &[BoundaryInput],
    diagnostics: &[BoundaryDiagnostic],
    window_properties: &std::collections::HashMap<
        u32,
        hares_envelope::thermal_solver::WindowSolarProperties,
    >,
    window_ids_sorted: &[u32],
    lut_provenance: &[Option<EnvelopeLutProvenance>],
) -> Result<ResolvedEnvelope, HaresError> {
    let mut boundaries = Vec::with_capacity(diagnostics.len());
    for diagnostic in diagnostics {
        let idx = diagnostic.boundary_idx;
        let Some(input) = boundary_inputs.get(idx) else {
            continue;
        };
        let Some(bd) = building.boundaries.get(idx) else {
            continue;
        };
        let same_zone = matches!(diagnostic.exterior_target, ExteriorTarget::Zone(zone) if zone == diagnostic.interior_zone_idx);
        let films = diagnostic.r_film_int_m2_k_w
            + if same_zone {
                0.0
            } else {
                diagnostic.r_film_ext_m2_k_w
            };
        let (layers, r_source) = resolved_layers(
            input,
            same_zone,
            &bd.boundary_type,
            bd.assembly_r_value_m2_k_w.is_some(),
            input.reported_r_total_m2_k_w.is_some(),
            bd.foundation_wall_spec.is_some(),
        )?;
        // The diagnostic supplies the effective resistance. Outside the legacy
        // ISO ground models it is the network's series with films included: an
        // outside-facing boundary's full layer series plus both films, or a
        // same-zone fin's kept-layer series plus the one interior film, so the
        // read-back's layers satisfy `sum(layers) + films == r_effective`. A
        // legacy ISO ground boundary instead reports its zone-to-ground total
        // and no layer list.
        let r_effective_m2k_w = diagnostic.r_total_m2_k_w;
        // The LUT provenance is index-aligned with the boundary inputs (and
        // thus with `building.boundaries`), so it is read strictly by the
        // diagnostic's `boundary_idx`, never by output position.
        let lut = lut_provenance.get(idx).cloned().flatten();
        boundaries.push(ResolvedBoundary {
            id: bd.id.clone(),
            kind: bd.boundary_type.clone(),
            area_m2: diagnostic.area_m2,
            r_effective_m2k_w,
            films_m2k_w: films,
            c_j_k: diagnostic.capacitance_j_k,
            same_zone,
            r_source,
            rc_path: diagnostic.path,
            layers,
            lut,
        });
    }
    // The resolved windows, in the thermal config's sorted surface-id
    // order: surface id is the boundary index (the wiring's rule), so the
    // id and area come from the boundary the surface id names.
    let mut resolved_windows = Vec::new();
    for surface_id in window_ids_sorted {
        let Some(properties) = window_properties.get(surface_id) else {
            continue;
        };
        let Some(bd) = building.boundaries.get(*surface_id as usize) else {
            continue;
        };
        resolved_windows.push(ResolvedWindow {
            id: bd.id.clone(),
            area_m2: properties.area_m2,
            u_w_m2k: properties.u_factor_w_m2_k,
            shgc: properties.shgc,
            overhang: properties.overhang.map(|overhang| ResolvedOverhang {
                depth_m: overhang.depth_m(),
                top_offset_m: overhang.top_offset_m(),
                height_m: overhang.height_m(),
                sky_dome_factor: overhang.sky_dome_factor(),
            }),
        });
    }
    Ok(ResolvedEnvelope {
        boundaries,
        windows: resolved_windows,
    })
}

/// The layers the network builds for one boundary, outside to inside, and
/// the winning source of the boundary's resistance: the precomputed LUT
/// layers when the boundary took that path (the declared assembly R's when
/// one is declared, else the row's own), the material layers' effective
/// resistances (the framing correction the parallel-path method applies)
/// when it took the material path, and a single layer carrying the
/// fallback assembly R when no layer stack exists. A material boundary with
/// `exterior_extra_r_m2_k_w > 0.0` reports that massless addition as a
/// leading exterior layer while keeping `RValueSource::MaterialLayers`.
/// Kiva-coupled slabs and below-grade foundation walls report their real
/// construction layer stacks.
fn resolved_layers(
    input: &BoundaryInput,
    same_zone: bool,
    kind: &BoundaryType,
    has_declared_r: bool,
    iso_foundation_wall: bool,
    typed_foundation_wall: bool,
) -> Result<(Vec<ResolvedLayer>, RValueSource), HaresError> {
    let kiva_coupled = matches!(
        input.ground_driver,
        hares_envelope::GroundDriver::KivaInterface { .. }
    );
    let kiva_source = match kind {
        BoundaryType::Slab => Some(RValueSource::KivaSlab),
        BoundaryType::FoundationWall => Some(RValueSource::KivaFoundationWall),
        _ => None,
    }
    .filter(|_| kiva_coupled);
    if *kind == BoundaryType::Slab && kiva_source.is_none() {
        return Ok((Vec::new(), RValueSource::SlabIso13370));
    }
    if *kind == BoundaryType::FoundationWall && iso_foundation_wall && kiva_source.is_none() {
        return Ok((Vec::new(), RValueSource::FoundationWallIso13370));
    }
    if !input.precomputed_rc.is_empty() {
        let layers = input
            .precomputed_rc
            .iter()
            .map(|l| ResolvedLayer {
                r_m2k_w: l.resistance_m2_k_w,
                c_j_m2k: l.capacitance_kj_m2_k * 1000.0,
            })
            .collect::<Vec<_>>();
        let kept = same_zone_kept_layers(layers, same_zone)?;
        let source = if let Some(source) = kiva_source {
            source
        } else if typed_foundation_wall {
            RValueSource::MaterialLayers
        } else if has_declared_r {
            RValueSource::DeclaredAssemblyR
        } else {
            RValueSource::LutRowR
        };
        return Ok((kept, source));
    }
    let Some(plan) = plan_material_layers(
        &input.material_layers,
        input.area_m2,
        input.framing_factor,
        same_zone,
    )?
    else {
        // The fallback-R path: the one lumped resistance the network
        // builds, reported as the single layer it is. The declared
        // assembly R is the lump's source when one is declared.
        let source = kiva_source.unwrap_or(if has_declared_r {
            RValueSource::DeclaredAssemblyR
        } else {
            RValueSource::FallbackR
        });
        return Ok((
            vec![ResolvedLayer {
                r_m2k_w: input.fallback_r_m2_k_w,
                c_j_m2k: 0.0,
            }],
            source,
        ));
    };
    let mut layers = Vec::with_capacity(
        plan.layers.len() + usize::from(!same_zone && input.exterior_extra_r_m2_k_w > 0.0),
    );
    if !same_zone && input.exterior_extra_r_m2_k_w > 0.0 {
        layers.push(ResolvedLayer {
            r_m2k_w: input.exterior_extra_r_m2_k_w,
            c_j_m2k: 0.0,
        });
    }
    layers.extend(plan.layers.iter().map(|l| ResolvedLayer {
        r_m2k_w: l.thickness_m / l.conductivity_w_m_k,
        c_j_m2k: l.density_kg_m3 * l.specific_heat_j_kg_k * l.thickness_m,
    }));
    Ok((layers, RValueSource::MaterialLayers))
}

/// The layers a same-zone boundary's network keeps: the EnergyPlus
/// adiabatic zero-flux cut ([`cut_same_zone_fin`]) applied to the stack,
/// each kept layer's resistance and capacitance scaled by its kept
/// fraction. A two-faced boundary keeps every layer. This is the same cut
/// the RC assembly builds from, so the read-back's layer series plus films
/// equals the diagnostic's effective resistance.
fn same_zone_kept_layers(
    layers: Vec<ResolvedLayer>,
    same_zone: bool,
) -> Result<Vec<ResolvedLayer>, HaresError> {
    if !same_zone {
        return Ok(layers);
    }
    let areal: Vec<(f64, f64)> = layers.iter().map(|l| (l.r_m2k_w, l.c_j_m2k)).collect();
    Ok(cut_same_zone_fin(&areal)?
        .into_iter()
        .map(|(idx, fraction)| ResolvedLayer {
            r_m2k_w: layers[idx].r_m2k_w * fraction,
            c_j_m2k: layers[idx].c_j_m2k * fraction,
        })
        .collect())
}

/// The infiltration inputs as the assembly resolved them, from the parsed
/// building's values (the ACH50 the leakage conversion produced, the ELA
/// converted from cm², the constant rate the synthetic inputs fix).
pub(crate) fn resolved_infiltration(
    building: &hares_input::hpxml::Building,
    aim2: Option<&Aim2Defaults>,
    shielding: Option<hares_physics::infiltration::ShieldingClass>,
) -> ResolvedInfiltration {
    ResolvedInfiltration {
        ach50: building.infiltration_ach50,
        ela_m2: building.infiltration_ela_cm2.map(|cm2| cm2 / 10_000.0),
        constant_ach: building.infiltration_constant_ach,
        height_m: aim2.map(|defaults| defaults.height_m),
        has_flue: aim2.map(|defaults| defaults.has_flue),
        shielding,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InteriorConvectionModel, InteriorLongwaveModel, RValueSource, ResolvedLayer,
        ResolvedPhysicsProfile, WindowInteriorConvectionModel, resolved_envelope, resolved_layers,
        same_zone_kept_layers,
    };

    #[test]
    fn resolved_physics_enum_tokens_are_fixed_readback_labels() {
        assert_eq!(ResolvedPhysicsProfile::Accurate.as_str(), "accurate");
        assert_eq!(ResolvedPhysicsProfile::Fast.as_str(), "fast");
        assert_eq!(
            ResolvedPhysicsProfile::ExperimentalScriptF.as_str(),
            "experimental_script_f"
        );
        assert_eq!(
            InteriorLongwaveModel::StarMeshExactT4.as_str(),
            "star_mesh_exact_t4"
        );
        assert_eq!(
            InteriorLongwaveModel::StarMeshLinearized293K.as_str(),
            "star_mesh_linearized_293k"
        );
        assert_eq!(
            InteriorLongwaveModel::ScriptFExperimental.as_str(),
            "script_f_experimental"
        );
        assert_eq!(
            InteriorConvectionModel::TarpPerStep.as_str(),
            "tarp_per_step"
        );
        assert_eq!(
            InteriorConvectionModel::AshraeSimpleFrozen.as_str(),
            "ashrae_simple_frozen"
        );
        assert_eq!(
            WindowInteriorConvectionModel::Iso15099.as_str(),
            "iso_15099"
        );
        assert_eq!(
            WindowInteriorConvectionModel::StaticUFactorFilm.as_str(),
            "static_u_factor_film"
        );
    }
    use hares_envelope::{BoundaryInput, ExteriorTarget, LayerInput};

    fn layer(r_m2k_w: f64, c_j_m2k: f64) -> ResolvedLayer {
        ResolvedLayer { r_m2k_w, c_j_m2k }
    }

    /// A two-faced boundary keeps every layer untouched.
    #[test]
    fn two_faced_boundary_keeps_every_layer() {
        let layers = vec![layer(0.5, 10.0), layer(0.25, 20.0)];
        let kept = same_zone_kept_layers(layers.clone(), false).expect("the cut succeeds");
        assert_eq!(kept, layers);
    }

    /// A symmetric same-zone stack takes the exact half cut: the middle
    /// layer keeps its interior half, the interior layer whole.
    #[test]
    fn symmetric_same_zone_stack_keeps_the_interior_half() {
        let layers = vec![layer(0.1, 8.0), layer(0.2, 12.0), layer(0.1, 8.0)];
        let kept = same_zone_kept_layers(layers, true).expect("the cut succeeds");
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].r_m2k_w.to_bits(), (0.2_f64 * 0.5).to_bits());
        assert_eq!(kept[0].c_j_m2k.to_bits(), (12.0_f64 * 0.5).to_bits());
        assert_eq!(kept[1].r_m2k_w.to_bits(), 0.1_f64.to_bits());
        assert_eq!(kept[1].c_j_m2k.to_bits(), 8.0_f64.to_bits());
    }

    /// An asymmetric same-zone stack cuts where the interior capacitance
    /// equals the surface's exact inside-face effective capacitance, and
    /// the kept series plus films is the diagnostic's effective resistance.
    #[test]
    fn asymmetric_same_zone_stack_cuts_at_the_zero_flux_plane() {
        let layers = vec![layer(0.5, 15.0), layer(1.5, 8.0)];
        let kept = same_zone_kept_layers(layers, true).expect("the cut succeeds");
        // C_eff = (15 * 0.25 + 8 * (0.5 + 0.75)) / 2 = (3.75 + 10) / 2 = 6.875,
        // so the cut plane sits 6.875 J/(m2*K) inside from the interior
        // face, within the interior layer (8): the cut layer is the
        // interior layer with fraction 6.875 / 8.
        assert_eq!(kept.len(), 1);
        let fraction = 6.875_f64 / 8.0;
        assert_eq!(kept[0].r_m2k_w.to_bits(), (1.5 * fraction).to_bits());
        assert_eq!(kept[0].c_j_m2k.to_bits(), (8.0 * fraction).to_bits());
    }

    /// A compacted diagnostic list still reads provenance by the original
    /// boundary index, not by the resolved output position.
    #[test]
    fn resolved_envelope_reads_lut_by_diagnostic_boundary_index() {
        use hares_envelope::boundary_rc::{BoundaryDiagnostic, RCPath};

        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let xml = std::fs::read_to_string(root.join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("the base fixture reads");
        let building = hares_input::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let defaults = hares_input::DefaultsStore::load(&root.join("python/hares/defaults"))
            .expect("the defaults tree loads");
        let conversion = crate::dwelling::convert_building_boundaries(
            &building,
            building.zones.len(),
            &defaults,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the fixture converts");
        let idx = conversion
            .lut_provenance
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, lut)| {
                (lut.is_some() && *lut != conversion.lut_provenance[0]).then_some(idx)
            })
            .expect("a later boundary has provenance distinct from boundary zero");
        let input = &conversion.inputs[idx];
        let diagnostic = BoundaryDiagnostic {
            boundary_idx: idx,
            ua_w_per_k: 1.0,
            r_total_m2_k_w: 1.0,
            capacitance_j_k: 1.0,
            n_rc_nodes: input.precomputed_rc.len(),
            interior_zone_idx: input.interior_zone_idx,
            exterior_target: input.exterior,
            area_m2: input.area_m2,
            r_film_int_m2_k_w: input.r_film_interior_m2_k_w,
            r_film_ext_m2_k_w: input.r_film_exterior_m2_k_w,
            r_zone_to_inner_m2_k_w: None,
            r_outer_half_m2_k_w: None,
            r_inner_half_m2_k_w: None,
            path: RCPath::Precomputed,
            inner_node: None,
            interior_emissivity: input.interior_emissivity,
            ground_driver: input.ground_driver,
            #[cfg(feature = "observe")]
            same_zone_kept_half: None,
            #[cfg(feature = "observe")]
            same_zone_film_r_m2_k_w: None,
        };
        let resolved = resolved_envelope(
            &building,
            &conversion.inputs,
            &[diagnostic],
            &std::collections::HashMap::new(),
            &[],
            &conversion.lut_provenance,
        )
        .expect("the non-contiguous diagnostic resolves");
        assert_eq!(resolved.boundaries.len(), 1);
        assert_eq!(resolved.boundaries[0].id, building.boundaries[idx].id);
        assert_eq!(resolved.boundaries[0].lut, conversion.lut_provenance[idx]);
    }

    /// `ResolvedEquipment` reports an HVAC controller for every
    /// thermostat-owning HVAC class and none for every other equipment class.
    #[test]
    fn resolved_equipment_exposes_hvac_controllers_for_every_hvac_class() {
        use hares_equipment::{ConfigPayload, EquipmentConfig, EquipmentRegistry};

        let registry = EquipmentRegistry::new();
        let thermostat_classes = [
            "Gas Furnace",
            "Electric Furnace",
            "Electric Baseboard",
            "Gas Boiler",
            "Electric Boiler",
            "Air Conditioner",
            "Room AC",
            "ASHP Cooler",
            "MSHP Cooler",
            "GSHP Cooler",
            "WSHP Cooler",
            "ASHP Heater",
            "MSHP Heater",
            "GSHP Heater",
            "WSHP Heater",
            "Ideal HVAC",
        ];
        for class in thermostat_classes {
            let config = EquipmentConfig::with_payload(
                class.to_string(),
                class.to_string(),
                ConfigPayload::default(),
            );
            let eq = registry
                .create(class, config)
                .unwrap_or_else(|err| panic!("create failed for '{class}': {err}"));
            let entry = super::ResolvedEquipment::from_equipment(eq.as_ref(), None, None);
            let controller = entry
                .hvac_controller
                .unwrap_or_else(|| panic!("{class} must expose its HVAC controller"));
            assert_eq!(controller, eq.hvac_controller().unwrap(), "{class}");
        }

        for class in [
            "Dehumidifier",
            "Gas Water Heater",
            "Battery",
            "PV",
            "EV",
            "Lighting",
            "HRV",
            "Protocol Bridge",
            "Gas Generator",
        ] {
            let config = EquipmentConfig::with_payload(
                class.to_string(),
                class.to_string(),
                ConfigPayload::default(),
            );
            let eq = registry
                .create(class, config)
                .unwrap_or_else(|err| panic!("create failed for '{class}': {err}"));
            let entry = super::ResolvedEquipment::from_equipment(eq.as_ref(), None, None);
            assert_eq!(entry.hvac_controller, None, "{class}");
        }
    }

    #[test]
    fn material_read_back_prepends_exterior_extra_r_for_band_limited_and_massless_layers() {
        let material = |thickness_m, conductivity_w_m_k, density, specific_heat| LayerInput {
            thickness_m,
            conductivity_w_m_k,
            density_kg_m3: density,
            specific_heat_j_kg_k: specific_heat,
            area_m2: 10.0,
        };
        let mut input = BoundaryInput {
            area_m2: 10.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![
                material(1.0, 0.04, 12.0, 840.0),
                material(0.10, 0.04, 0.0, 0.0),
            ],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 1.25,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };

        let (layers, source) = resolved_layers(
            &input,
            false,
            &hares_input::hpxml::BoundaryType::Wall,
            false,
            false,
            false,
        )
        .expect("material read-back resolves with exterior extra R");
        assert_eq!(source, RValueSource::MaterialLayers);
        assert_eq!(layers.len(), 3);
        assert_eq!(layers[0].r_m2k_w.to_bits(), 1.25f64.to_bits());
        assert_eq!(layers[0].c_j_m2k.to_bits(), 0.0f64.to_bits());
        assert!((layers[1].r_m2k_w - 25.0).abs() < 1e-12);
        assert!((layers[1].c_j_m2k - 12.0 * 840.0).abs() < 1e-9);
        assert!((layers[2].r_m2k_w - 2.5).abs() < 1e-12);
        assert_eq!(layers[2].c_j_m2k.to_bits(), 0.0f64.to_bits());

        input.exterior_extra_r_m2_k_w = 0.0;
        let (layers, source) = resolved_layers(
            &input,
            false,
            &hares_input::hpxml::BoundaryType::Wall,
            false,
            false,
            false,
        )
        .expect("material read-back resolves without exterior extra R");
        assert_eq!(source, RValueSource::MaterialLayers);
        assert_eq!(layers.len(), 2);
    }

    #[test]
    fn material_read_back_uses_the_area_weighted_cut() {
        let material = |thickness_m, density, specific_heat, area_m2| LayerInput {
            thickness_m,
            conductivity_w_m_k: 1.0,
            density_kg_m3: density,
            specific_heat_j_kg_k: specific_heat,
            area_m2,
        };
        let input = BoundaryInput {
            area_m2: 20.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Zone(0),
            material_layers: vec![
                material(0.4, 100.0, 250.0, 10.0),
                material(1.0, 100.0, 50.0, 20.0),
            ],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };

        let (kept, _) = resolved_layers(
            &input,
            true,
            &hares_input::hpxml::BoundaryType::Wall,
            false,
            false,
            false,
        )
        .expect("the area-weighted cut succeeds");

        assert_eq!(kept.len(), 1);
        assert!((kept[0].r_m2k_w - 17.0 / 18.0).abs() < 1e-12);
        assert!((kept[0].c_j_m2k - 5_000.0 * 17.0 / 18.0).abs() < 1e-9);
    }
}
