//! RC network envelope model with state-space solvers.

// The unit-test binary installs the counting allocator so the fluid
// solver's per-site allocation witness reads real per-thread counts; it
// applies to this crate's test build alone.
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: hares_types::alloc_count::CountingAllocator =
    hares_types::alloc_count::CountingAllocator;

pub use hares_physics::kiva_2d::FoundationFace;

pub mod boundary_rc;
pub mod electrical_solver;
mod flat_lu;
pub mod fluid_solver;
pub mod humidity_solver;
pub mod interzone_mixing;
pub mod longwave_radiation;
pub mod rc_network;
pub mod state_space;
pub mod thermal_remap;
pub mod thermal_solver;

pub use boundary_rc::{
    BoundaryDiagnostic, BoundaryInput, BoundaryRcError, BuildingRC, EnvelopeDiagnostics,
    ExteriorTarget, FloatingSurfaceSchurMap, GroundDriver, InteriorLwrMethod, LayerInput,
    MAX_UNIQUE_GROUND_DRIVERS, PlannedMaterialLayer, PlannedMaterialStack, PrecomputedRCLayer,
    RCPath, SkinCoupling, SurfaceLayerInfo, ZoneInput, assemble_building_rc,
    assemble_building_rc_with_schur_and_outer_targets, assemble_building_rc_with_schur_targets,
    derive_zone_capacitances, parallel_path_conductivity, plan_material_layers, skin_rad_coupling,
    star_mesh_window_interior_convection_w_m2_k,
};
pub use electrical_solver::{
    BusElectricalState, ElectricalSolver, ElectricalSolverConfig, ElectricalSolverError,
    SolverZipCoefficients,
};
pub use fluid_solver::{FluidSolver, FluidSolverConfig};
pub use humidity_solver::{
    HUMIDITY_PAYLOAD_ALPHA_OFFSET, HUMIDITY_PAYLOAD_CONDENSATION_FLAG_OFFSET,
    HUMIDITY_PAYLOAD_CONDENSATION_MASS_KG_OFFSET, HUMIDITY_PAYLOAD_STRIDE,
    HUMIDITY_PAYLOAD_W_NEW_OFFSET, HUMIDITY_PAYLOAD_ZONE_ID_OFFSET, HumiditySolver,
    HumiditySolverConfig,
};
pub use interzone_mixing::{
    DoorwayFlow, InlineCholesky, InterzoneMixingError, InterzoneMixingRecord, MixingEdge,
    PivotedLu, assemble_mixing_laplacian, brown_solvason_doorway_flow,
};
pub use longwave_radiation::{
    EMISSIVITY_DEFAULT, EMISSIVITY_RADIANT_BARRIER, EMISSIVITY_WINDOW, ExteriorSurface,
    INTERIOR_SOLAR_ABSORPTANCE_DEFAULT, InteriorSurface, SOLAR_ABSORPTANCE_DEFAULT,
    SOLAR_ABSORPTANCE_RADIANT_BARRIER, STEFAN_BOLTZMANN, exterior_longwave_w,
    exterior_longwave_w_m2, interior_longwave_linearised_w, interior_longwave_net_w,
    linearised_h_r, sky_view_factor,
};
pub use rc_network::{NodeId, RCNetwork, RCNetworkError, parallel_resistance};
pub use state_space::{
    ColumnCoupling, OutputMapping, ScalarSolveTarget, SolveScratch, StabilityResult,
    StateSpaceError, StateSpaceModel, VentilationFlowModel, WoodburyScratch, ZERO_GAIN_EPSILON,
    coalesce_column_couplings, discretize_auto, discretize_zoh, eigenvalue_check, matrix_exp,
    van_loan_discretize,
};
pub use thermal_solver::{
    AirflowControl, BoundaryCategory, BoundaryDiagnosticInfo, DoorwayConfig, DoorwayOpenFraction,
    DrivingTemp, EnvelopeComponentGains, ExteriorSurfaceInfo, GroundDomainInitialization,
    GroundDomainSnapshot, GroundInterface, GroundInterfaceReconstruction, IdealCapacityRequest,
    IdealCapacityTarget, InfiltrationMethod, InteriorConvectionSurface, InteriorExchangeConfig,
    InteriorLwrZoneConfig, InteriorRadiationEnclosure, InteriorRadiationSurface,
    InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, InteriorSurfaceInfo, KivaGroundDomainConfig,
    MechanicalVentilationParams, MixingSnapshotRecord, NaturalVentilationConfig,
    NaturalVentilationPolicy, PreparedThermalRestore, PreparedVentilationRoster,
    ScheduledVentilationCombination, StateSpaceWiring, THERMAL_SNAPSHOT_SCHEMA_VERSION,
    ThermalInputPhase, ThermalSnapshot, ThermalSolver, ThermalSolverConfig, ThermalSolverError,
    VentilationRosterUpdate, WindowInteriorConvectionSurface, WindowSolarProperties,
    ZoneEnvelopeGains, ZoneSensibleBreakdown,
};
#[cfg(feature = "profiling")]
pub use thermal_solver::{IdealCapacityCounters, KivaGroundCounters};
