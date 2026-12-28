# Envelope mutation integration contract

Durable technical contracts and multi-zone integration ownership for the
envelope-mutation foundations on `feat/250-envelope-mutation`. This record is
non-public engineering documentation; public `docs/` remain the user-facing
contract.

## Core types and APIs

### `hares-types::EnvelopePatch`

- `compose(&self, later: &Self) -> Result<Self, HaresError>` validates `later`
  and the composed result.
- Relative fields accumulate (`attic_r_add_m2_k_w` and
  `floor_r_add_m2_k_w` additively, `wall_r_mult` multiplicatively); door
  U-factor and R-value are mutually exclusive with the later representation
  clearing the earlier one.
- `window_overhang` merges field-wise: `depth_m` and `top_offset_m` are
  last-effective-wins while `height_m` carries the earlier override when the
  later patch leaves it `None`, including across a clearing overhang target.
  The serialized wire shape is unchanged; explicit aperture reset is not a
  capability of this patch type.
- `WindowOverhangPatch::validate` rejects negative/non-finite depth or top
  offset and non-positive/non-finite `height_m` when set.

### `hares-core::envelope_retrofit`

- `apply_post_lut_envelope_patch(patch: &EnvelopePatch, building: &mut
  Building, inputs: &mut [BoundaryInput]) -> Result<Vec<(usize,
  ConditionedSlabRetrofit)>, HaresError>`. The patch is validated up front, a
  neutral patch is a no-op, every mutation is staged so a rejected target
  leaves building and inputs untouched, and the returned conditioned-slab
  retrofits are in building boundary order.
- `apply_window_optical_patch`: overhang clear preserves existing aperture
  provenance (`WindowHeight::Overhang(h)` becomes
  `WindowHeight::NonPositiveOverhang(h)`) and re-establishes
  `WindowHeight::Configured(h)` when a composed clearing target carries a
  `height_m` override. An absent aperture height derives from
  `hares_envelope::NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M`.
- Boundary targeting resolves the boundary endpoints through the building's
  modelled `Zone` records: the interior must be a conditioned indoor zone and
  the exterior must be a modelled unconditioned zone, outdoor air, or an
  unrecognised exterior text, excluding conditioned, ground, and adiabatic
  endpoints. The five targeting predicates take the building and boundary and
  read `ZoneRef`, `ZoneKey`, `Conditioning`, and `SpaceKind`.
- Door targeting is a conditioned interior, `BoundaryType::Door`, and an
  above-grade unconditioned exterior (including `Conditioned -> Garage`
  service doors, excluding `Garage -> Outdoor`, same-zone, and unconditioned
  doors).
- `door_target_material_resistance(boundary: &Boundary, patch: &EnvelopePatch)
  -> Result<Option<f64>, HaresError>` and `apply_door_retrofit(boundary:
  &Boundary, input: &mut BoundaryInput, patch: &EnvelopePatch) ->
  Result<bool, HaresError>` always subtract the boundary's
  OpenStudio-HPXML standard combined rating film sum
  (`standard_air_film_sum(boundary, exterior_zone_type)`, with outdoor
  adjacency selected by a `ZoneRef::Outdoor` exterior endpoint and the
  inter-zone convention for every other endpoint), never runtime
  convection-only boundary films. This applies uniformly to precomputed,
  material, and fallback paths.
- `retrofit_conditioned_slab(building: &Building, boundary: &Boundary,
  current_precomputed_rc: &[PrecomputedRCLayer], floor_r_add_m2_k_w: f64) ->
  Result<Option<ConditionedSlabRetrofit>, HaresError>` shares
  `resolve_slab_ground_input` and `kiva_slab_layers` with live conversion.
  With a non-empty current Kiva stack it requires the exact expected
  concrete/carpet tail bitwise, every leading layer to be massless and
  positive, and the leading sum to be at least the base whole-slab
  insulation; it then adds the floor R, revalidates through ISO 13370, and
  never mutates `boundary.slab_spec`. `apply_post_lut_envelope_patch` passes
  `&inputs[index].precomputed_rc` while resolving each slab before mutation.

### `hares-envelope::boundary_rc`

- `BoundaryInput.exterior_extra_r_m2_k_w: f64` is an in-memory scalar
  (`0.0` disables) carrying a massless exterior resistance for a material-layer
  boundary without promoting it to `precomputed_rc`. Validation is
  fail-closed and names the boundary index and value: non-finite or negative
  values are rejected everywhere; nonzero values are rejected on zero-area,
  precomputed, same-zone, and fallback-R boundaries.
- `build_layered_boundary` folds the scalar into the material path:
  `r_fin_m2_k_w` includes the addition, `edges_abs[0]` adds `extra /
  outer_area`, and `r_outer_half` adds `extra`. `caps_abs`, node allocation,
  the inner edge, the `MIN_CAPACITANCE_J_K` clamp, and fit-exceedance counting
  are unchanged. Physical material layers, framing factor, and band-limited
  ladder resolution stay live.
- `prepend_opaque_r_add` accumulates the scalar on the material path with
  checked finite arithmetic and leaves layers/framing untouched;
  `scale_boundary_material_resistance` and `current_material_resistance`
  include it; `apply_envelope_scales` multiplies it by `opaque_r_scale`; and
  `resolved_layers` prepends `ResolvedLayer { r_m2k_w: extra, c_j_m2k: 0.0 }`
  on the material branch while keeping `RValueSource::MaterialLayers` and
  `RCPath::MaterialLayer`.

### Thermal epoch guard

- `AS_ASSEMBLED_THERMAL_EPOCH = 0` is the only epoch source on the foundation
  branch. Crate-private `ObservationPlan::from_telemetry` and `from_surface`
  require an explicit `current_thermal_epoch: u64` and stamp
  `Some(current_thermal_epoch)` iff at least one resolved source binds a mass
  node; plans without mass-node bindings stay `None`.
- `ObservationPlan::with_thermal_epoch(self, u64) -> Self` restamps epoch
  metadata only and never rebinds mass-node indices; use it only on a plan
  freshly rebuilt or re-resolved against the new topology.
  `ObservationPlan::check_thermal_epoch(&self, u64) -> Result<(),
  HaresError>` checks only the stamped epoch (`HaresError::Control` on
  mismatch).
- `BatchObservationPlan` stores private `dwelling_bldg_ids: Vec<i64>`
  populated from `Dwelling::bldg_id` at compile.
  `BatchObservationPlan::{with_thermal_epochs, check_thermal_epochs}` and
  `FleetObservationPlan::{with_thermal_epochs, check_thermal_epochs}` return
  the fleet `Result<Self>` / `Result<()>` with:
  - `FleetError::ObservationThermalEpochLength { expected, got }`
  - `FleetError::ObservationThermalEpochMismatch { index, bldg_id,
    required_epoch, current_epoch }`
  `has_thermal_epoch_guard()` false disables only epoch-mismatch rejection;
  a roster-length mismatch still fails closed. There is no
  `From<HaresError> for FleetError`. Python
  `steppable_error_to_py_err` maps both new variants to `PyValueError` with
  their structured counts, `bldg_id`, index, and epochs.

## Ownership split at assembly and solver rebuild

- `assemble_building_rc` owns boundary chain emission and zone air slots:
  per-boundary `BoundaryNodeChain`s (`boundary_idx`, `layer_idx`, capacitor
  nodes exterior-to-interior with state rows and capacitances) and zone-row
  slots. Floating surface nodes (`StarMesh` interior/exterior surface nodes)
  join the radiation neighbourhood but are not capacitor-chain nodes.
- The caller supplies real `ZoneId`s and surface/ground anchors; the
  assembler does not know building identities or ambient anchors.
- `StateSpaceWiring` in `crates/hares-core/src/dwelling/solver_builder.rs`
  owns forcing-column keys and indices (`ThermalInputProvenance` channels for
  `last_u` and `floor_buoyancy_pre_u`). `BuildingRC` owns `b_ext`,
  `outdoor_col`, `ground_cols`, and `zone_state_rows`.
- The test-side derivation in
  `crates/hares-core/tests/envelope_mutation_foundations.rs` documents the
  expected provenance content and cross-checks it against `layer_info`; it is
  a provisional test oracle to be replaced by assembler-emitted provenance.
- A patch rebuild preserves `EnergyClosureReport` unchanged at `t*` with no
  synthetic `record_step`, and preserves `pv_roof_coverage` across
  `EnvironmentManager` / `SolarProjectionPlan` rebuilds. Additional
  solver/snapshot handoff state (`ThermalSnapshot.last_mixing`, Kiva ground
  state, warm starts, ventilation state) is carried forward by the candidate
  solver rebuild; none of it is serialized into provenance or epoch.

## Mandatory post-multi-zone integration rules

1. Add a non-serialized private `Dwelling::thermal_topology_epoch: u64`
   initialized to `0`, plus a getter. Replace the temporary
   `AS_ASSEMBLED_THERMAL_EPOCH` pass-through in
   `observation_plan_with_policy_and_warn` with the dwelling's current epoch
   and remove the placeholder when unused.
2. In `Dwelling::observe_into`, after the output-buffer length check and
   before the step-0 NaN fast path, call
   `plan.check_thermal_epoch(self.thermal_topology_epoch())?` so a stale
   mass-node plan fails closed before returning placeholder NaNs.
3. In `SteppableFleet::step_batch_into` Phase 1, after `check_fleet` and the
   output length checks and before staging or mutating any dwelling, check
   every plan against its home's current epoch through a no-allocation helper
   that returns `ObservationThermalEpochMismatch` (with `bldg_id`, roster
   index, and both epochs). No `From<HaresError> for FleetError`.
4. Increment `thermal_topology_epoch` only after a committed
   `patch_envelope` swap or a topology-swapping restore. Preserve the epoch on
   a same-topology restore. Keep `with_thermal_epoch` for freshly rebuilt or
   re-resolved plans only; never use it to bless stale mass-node bindings.
5. Keep epoch and provenance non-serialized: no checkpoint or thermal snapshot
   schema bump for these fields unless separately authorized. The checkpoint
   gains `effective_envelope_patch: Option<EnvelopePatch>` under its own
   version process; provenance and epoch remain runtime-only.
6. Keep the five targeting predicates in `envelope_retrofit.rs` on the
   multi-zone `ZoneRef` / `ZoneKey` / `Conditioning` / `SpaceKind` model, and
   preserve `ResolvedModel.doorways` and `ThermalSnapshot.last_mixing` during
   patch/restore.
7. Recompute or update `boundary_conversion.ground_domains` from the returned
   `ConditionedSlabRetrofit` values before constructing a candidate solver's
   `ground_domains`; the retrofit's `floor_surface_resistance_m2_k_w()` is the
   planner input and its layer stack replaces the slab boundary's
   `precomputed_rc`.

## Required post-integration tests

- Live `Dwelling::observe_into` with a stale mass-node plan fails closed
  before the step-0 NaN path.
- `SteppableFleet::step_batch_into` with one stale home fails with
  `ObservationThermalEpochMismatch` naming `bldg_id`, index, and both epochs,
  and mutates no home.
- A plan rebuilt against the new epoch succeeds; a same-topology restore
  preserves the epoch; a topology-swapping restore increments it; checkpoint
  round-trips do not serialize epoch or provenance.
- Real-assembly provenance emission replaces the test-side derivation, with
  `StarMesh` coverage showing floating surface nodes outside the capacitor
  chains and a live end-to-end `patch_envelope` before/after-step flow.
