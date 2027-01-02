# Changelog

User-visible changes to HARES, one section per release, newest first.
Each section itemizes what its release added to, changed in or removed
from the surfaces [VERSIONING.md](VERSIONING.md) names, with the
replacement named for everything taken away. The numeric log (what
moved, why, and the golden fixtures re-captured) stays in
[docs/python.md](docs/python.md) under "Numeric changes".

## Changes in this release

Every callable, class and keyword added to, changed in or removed from
`hares._hares` since `ebdb1a17`, each removed or renamed one with its
replacement, plus the user-visible behavior changes in the same surfaces.

- Changed: per-equipment rollback snapshots and HVAC thermal validation use
  cached declared-port scopes for audited built-in equipment instead of
  copying and scanning unrelated accumulators, and per-equipment contract
  validation uses a packed capability bitmask for its declared-field presence
  check with cold-path error and warning formatting. The additive Rust
  `Equipment::writes_only_declared_ports` boundary defaults to `false`,
  preserving full-table capture, swap rollback, and thermal validation for
  external, host, Python, and arbitrary custom equipment; the additive
  `validate_port_core_thermal_consistency_for_indices` shares the aggregate
  thermal tolerance and diagnostics with the full-table validator. `PortSlots`
  fields and serialization, physics outputs, error behavior, validation
  coverage, rollback semantics, and checkpoint schemas are unchanged.
- Changed (validation-breaking): for a declared `Instant` alignment at any
  non-`RunPeriod` report frequency, single-process `Fleet.simulate`, fleet
  shard/fragment producers, and coordinator merge now enforce the same
  fleet-wide common-window rule: the intersection of all resolved homes' runs
  in that fleet (or producer slice) must contain at least one whole reference
  period of the declared offset's calendar. Previously `Fleet.simulate` compared each home only with the first
  reference home and could accept staggered runs with an empty aggregate while
  `coverage.weight_ok != 0`; such fleets now fail with
  `FleetError::HeterogeneousTimeGrid` (Python `ValueError`) attributed to the
  fleet's first resolved reference home, while a shard producer rejecting a
  locally invalid slice may name its local reference home. `RunPeriod`,
  `LocalClock`, implicit alignment, manifest format version 1, and fold/schema
  shapes are unchanged.

- Added: opt-in framed binary single-dwelling checkpoints and snapshots
  through the keyword-only `format="json"|"binary"` argument on
  `Dwelling.save_state`, `Dwelling.snapshot_state`, and
  `Dwelling.save_checkpoint` (JSON remains the default and preserves the
  legacy JSON bytes; `"binary"` emits the `HARESDC\0` envelope-1 postcard
  frame with a trailing CRC-32/ISCSI checksum). `load_state`, `restore_state`,
  `restore_building_state`, and `load_state_with_runtime` auto-detect both
  formats, `Dwelling.__reduce__` embeds the binary form while legacy JSON
  pickles still restore, and the gym environments capture their initial
  snapshots in binary. Rust exposes `CheckpointCodec`, `SNAPSHOT_MAGIC`,
  `DwellingCheckpoint::{to_bytes_with_codec, estimated_binary_frame_len,
  from_bytes_auto, save_with_codec}`, and tempfile-backed atomic checkpoint
  file saves. Any other `format` value raises `ValueError` before the dwelling
  is touched; `CHECKPOINT_VERSION` remains 45.

- Changed: checkpoint restore stages the thermal solver's restored state,
  ground domains, doorway operator, and replacement scratch before an
  infallible zero-allocation commit, and `restore_building_state` stages the
  fresh ventilation roster before mutating the dwelling; the full solver
  clone that thermal restore staging previously made and the duplicate
  thermal validation are removed. Restored trajectories remain bitwise and
  atomic, and the doorway validation cost is measured separately in
  `docs/fleet-performance-measurements.md`.

- Added: balanced contiguous fleet sharding and streaming fragment production
  through Rust `FleetShardPlan`, `FleetShardSpec`, `Fleet::shard`,
  `FleetResultSink`, `ArrowIpcFleetSink`, `Fleet::simulate_to_sink`, and
  `Fleet::simulate_to_fragment`, plus Python `FleetShardPlan`,
  `FleetShardSpec`, `FleetRunSummary`, `Fleet.shard`, and
  `Fleet.simulate_to_fragment`; the summary's read-only `memory_usage`
  property reports its captured final `FleetMemoryUsage`. Each fresh fragment
  directory contains six canonical uncompressed Arrow IPC tables and a
  `manifest.json` written last
  with the version-1 schema digest, row counts, byte lengths, and per-file
  SHA-256 hashes. Streaming failures and zero-covered-weight behavior are
  typed through `FleetRunFailures`, `NoCoveredWeightStream`, and `FleetSink`,
  with matching Python exception mappings and memory-budget integration.

- Added: deterministic coordinator merge through Rust
  `FleetShardPlan::merge_shards`, `Fleet::merge_shards`, `FleetMergeOptions`,
  and table-level `FleetMergedResult`, plus the matching Python merge methods
  and read-only result/table wrappers. Merge validates manifests, paths,
  coverage, alignment, selection, streaming SHA-256 hashes, Arrow IPC schemas,
  row coordinates, and completeness before recomputing aggregate,
  covered-weight, and homes tables in global home order; malformed fragments
  and coverage failures map to Python `ValueError`. Optional merge budgets
  cover fold cells, reconstructed rows, final tables, and opt-in failure
  strings.

- Added: opt-in memory budgeting on streaming batch `Fleet.simulate(...,
  *, memory_budget_bytes=None, per_dwelling_bytes=None,
  fixed_reserve_bytes=0)` with the same strict `ValueError` validation, chunk
  clamping to the admitted home count, pre-chunk/actual-outcome/`fold_cells`
  (including mid-fold enum label and count-vector widening)/final-`results`
  refusals, and bitwise parity for fitting budgeted runs. Rust exposes
  `FleetSimulateOptions`, `Fleet::simulate_with_options`, and
  `FleetResult::memory_usage()`; Python exposes the read-only on-demand
  `FleetResult.memory_usage` property with final-result zeroing semantics.
- Added: opt-in fleet memory budgeting on resident `SteppableFleet`
  construction (`from_configs(..., *, memory_budget_bytes=None,
  per_dwelling_bytes=None, fixed_reserve_bytes=0)` and `from_hpxml_batch`
  matching keywords), Rust `MemoryBudget`, `MemoryComponent`,
  `FleetMemoryUsage`, `SteppableFleetOptions`, additive
  `SteppableFleet::{from_configs_with_options,
  from_parsed_inputs_with_options, try_from_prepared_with_options,
  memory_usage}` and snapshot/restore `Checkpoint` admission (Python adds its
  `PyBytes` output copy). Python exposes `SteppableFleet.memory_usage()` and
  the read-only `FleetMemoryUsage` result. Fitting budgeted runs match
  unbudgeted runs bitwise; independently constructed snapshots carry equal
  decoded checkpoints
  and runtime sidecars, while repeated snapshots of one unchanged live fleet
  remain byte-identical. `FleetError` gains `MemoryBudgetExceeded` and is
  now `#[non_exhaustive]`, so downstream exhaustive Rust matches need a
  wildcard arm. Python budget refusals raise `HaresSimulationError` with
  `component`, `budget_bytes`, `accounted_bytes`, `attempted_bytes`,
  `fixed_reserve_bytes`, `home_index`, `bldg_id`, and `homes_admitted`
  attributes.
- Added: diagnostic process-memory readings through Python
  `hares.process_memory_usage() -> ProcessMemory` (read-only `rss_bytes`,
  `peak_rss_bytes`, and `source`) and Rust `hares_types::process_memory()` /
  `ProcessMemory`. On Linux the values come from one `/proc/self/status` read
  with checked KiB-to-bytes conversion; failures yield `None` with a warning
  and non-Linux reports `source="unavailable"`. The measurement is diagnostic
  only and never participates in admission, budgeting, or step accounting.
- Changed: distributed wheels now declare PEP 639 `license = "BSD-3-Clause"`
  and `license-files`, and ship `LICENSE`, `THIRD_PARTY_NOTICES.md`, and
  `THIRD_PARTY_RUST_NOTICES.txt` under `dist-info/licenses/`.

- Added: warm-up non-convergence diagnostics identify every failing zone and
  its failed checks through `WarmupResiduals.failing_zones`, the frozen
  `WarmupZoneResiduals` result class, and the `WarmupCheck` enum; the warning
  and residual reprs name the same diagnostics. The worst-temperature summary
  is retained, converged JSON records keep their previous shape, and the
  checkpoint schema advances from 43 to 44 (an intermediate unreleased schema;
  the physics-profile change below then advances it to 45, the final release
  `CHECKPOINT_VERSION`). Warm-up daily HVAC peaks now count
  total sensible delivery (convective plus long-wave radiant), with no numeric
  change for the current equipment catalogue.
- Added: explicit physics fidelity profiles through
  `SimulationConfig.physics_profile` (top-level `physics_profile` in a
  `SimulationConfig` TOML document, or `[simulation].physics_profile` inside a
  dwelling/manifest `[simulation]` table; Rust `hares_input::PhysicsProfile`,
  Python `SimulationConfig(..., physics_profile="accurate")` with getter/setter,
  `__repr__`, and `ValueError` naming both accepted labels). The accepted
  values are `"accurate"` (the default) and `"fast"`; an absent
  `SimulationConfig` key resolves to `"accurate"`, unknown tokens are rejected,
  and the value always serializes explicitly. It travels through provenance, replay exports,
  checkpoints, fleet snapshots, and golden manifests/headers; no HPXML
  element, override key, environment variable, CLI flag, feature flag, or
  global selector changes it. `DescribeFields`/input-schema metadata document
  the field without an input schema version change.
- Added: effective physics read-back on `ResolvedModel.physics` and the
  Python `Dwelling.resolved_model()["physics"]` /
  `DwellingBlueprint.validate()["physics"]` dict (`ResolvedPhysicsDict`) with
  the built solver's effective `profile`, `interior_longwave`,
  `interior_convection`, and `window_interior_convection` tokens, plus
  zero-eligible fallbacks and readback-only experimental ScriptF labels. There
  is no duplicate top-level `physics_profile` field or key.
- Added: `Fleet::from_resstock(..., physics_profile: Option<PhysicsProfile>)`
  and Python `Fleet.from_resstock(..., physics_profile="accurate")`, threaded
  through `resstock_sim_config` to every built home. Fleet construction
  enforces one profile per aggregating fleet: `Fleet::from_buildings`,
  `SteppableFleet` constructors, Python wrappers, and multi-dwelling
  gym/vector runtimes reject mixed profiles with typed
  `FleetError::HeterogeneousPhysicsProfiles` / Python `ValueError` naming both
  homes and both profiles before partial preparation errors are returned.
  `VecDwellingGymEnv` is explicitly exempt because its environments are
  independent instances;
  separate fleets may use different profiles; `SimulationPlan` keeps one
  profile across segments.
- Changed (migration): a simulation configuration or replay export that omits
  `physics_profile` now resolves to the default `accurate` profile, which
  runs the exact interior-exchange physics (unified two-sided TARP convection,
  exact-minus-linear T^4 StarMesh longwave, dynamic ISO 15099 window
  convection). Users needing the legacy simplified interior wiring must opt in
  explicitly with `physics_profile = "fast"`. In this release `fast` is a
  provisional, unadvertised opt-in: the committed measured validation envelope
  records legitimate cases above its pre-registered ceilings, and the paired
  resource campaign does not pass every affected wall/RSS comparison, so it
  makes no BESTEST, A3, EnergyPlus-parity, or performance claim. Three
  committed Fast golden manifests and short-window Fast pins lock
  representative outputs.
- Changed (migration): there is no pre-exact bitwise compatibility promise.
  `fast` omits the retired slab floor-buoyancy projection and does not promise
  bitwise identity with pre-profile builds on slab homes or any eligible exact
  interior-exchange case; consumers needing old-engine bits must pin an old
  engine build. Old replay exports without `physics_profile` default to
  `accurate` and are not guaranteed exact under a newer engine.
- Changed (breaking): `CHECKPOINT_VERSION` advances from `44` to `45`.
  `DwellingCheckpoint` gains a required top-level `physics_profile` with no
  serde default; checkpoints written at version 44 or earlier are rejected
  with a version-mismatch error, and there is no checkpoint-level legacy
  compatibility claim across profile layouts. A same-profile full checkpoint
  restore continues bitwise and re-saves the same checkpoint bytes; a
  cross-profile restore fails before thermal validation or mutation, with
  `HaresSimulationError` for
  a dwelling (including pickle rebuild) and `ValueError` for a
  `SteppableFleet` snapshot restore. Experimental ScriptF refuses checkpoint
  save/load/prepare/restore with `InvalidState`. Raw `ThermalSnapshot` schema
  11 `migrate_legacy_window_inputs` remains asymmetric (a Fast raw snapshot
  restored into Accurate is zero-filled and accepted as legacy; an Accurate
  raw snapshot into Fast fails on input length) and is not a bidirectional raw
  cross-profile rejection. `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`11`),
  `HARESFS\0 ENVELOPE_VERSION` (`4`), and `RUNTIME_STATE_VERSION` (`2`) are
  unchanged.
- Changed: `frame_golden` now requires an explicit, validated
  `physics_profile` on `GoldenDoc` and every manifest (no serde default; no
  golden format version field). Dwelling/fleet manifests require
  `[simulation].physics_profile` and reject a top-level key; `resstock_fleet`
  requires the top-level key and rejects `[simulation]`. A header/manifest
  mismatch fails with typed `FrameGoldenError::PhysicsProfileMismatch` naming
  the golden path, header profile, and manifest profile before any run,
  digest, or frame write in Compare, Delta, `compare_all_one`, and materialize;
  the ResStock adapter passes the manifest profile to `Fleet::from_resstock`.
  All twelve committed manifests now declare explicit `"accurate"` profiles,
  and their golden documents were re-captured cleanly with matching headers;
  payload digests are unchanged.
- Added: physics-profile validation harness `tests/profile_validation.rs`
  with `tests/profile_validation/{corpus.rs,metrics.rs,envelope.rs}` covering
  the two-profile metric kernel, corpus SHA-256 fingerprints, declared-envelope
  schema and integrity checks, short paired integration and invariant runs,
  and the explicitly ignored full annual paired A/B/C release/manual gate; the
  `physics-profile-validation` CI job runs the fast tests on pull requests.
  The committed declared envelope
  `tests/fixtures/profile-validation/fast-envelope.json` records the frozen
  corpus run, observed maxima, and ceiling verdict: Fast records legitimate
  cases above the pre-registered ceilings (Case 195, 395, and 950 cooling
  hourly load MBE and delivered-energy ratio, and the delivered-energy active median), so
  Fast remains provisional and unadvertised with no BESTEST, A3,
  EnergyPlus-parity, or performance claim. No schema, checkpoint, Accurate
  golden, band, tolerance, or benchmark threshold changed.
- Added: `scripts/nzertf_measured_baseline.py`, a thin host-only adapter that
  merges NZERTF measured-baseline 20-probe indoor RMSE and whole-home/sub-meter
  diagnostics for both profiles from the established calibration evaluator
  into the declared envelope without re-baselining Accurate, with pure unit
  tests in `tests/python/test_nzertf_measured_baseline.py`.
- Added: Fast timestep convergence coverage across the two live BESTEST
  sweep suites and the ResStock 72-hour load checks, plus dedicated short-window
  Fast zero-ULP pins in `tests/bestest/fast_pins.rs` and three representative
  Fast golden manifests (`fast_profile_dwelling_900s`,
  `fast_profile_fleet_300s`, `fast_profile_resstock_hourly`) whose headers
  declare `fast`; all fifteen compare bitwise identical under
  `frame_golden compare-all` (fourteen in the default lane and
  `full_year_900s_dst` in the `-F dst` lane).
- Added: paired release performance, peak-RSS, allocation census, and
  checkpoint measurement runner `scripts/bench_physics_profiles.py`,
  profile-aware `crates/hares-core/examples/profile_sim.rs`, and pure unit tests
  in `tests/python/test_bench_physics_profiles.py`, with the measured section
  in `docs/validation.md`. The campaign measured 15 of 26 affected workload
  comparisons passing both wall and peak-RSS ratios and 11 failing, reported
  as measured without widening any threshold; the retention-review trigger did
  not fire, the benchmark gate keeps `THRESHOLD_RATIO=1.20` and
  `ACCEPTED_RATIOS=()`, and the external EnergyPlus comparison remains pending
  with no parity or speed claim.

- Added: multi-head mini-split support with one shared variable-speed outdoor
  condenser serving `N >= 2` indoor heads on unique conditioned zones. HPXML
  `<HeatPump><extension><MultiHeadMiniSplit>`, `ZoneManifest` and synthetic
  TOML `[[mini_split_systems]]`, and the programmatic builder declare the same
  composite with dual outdoor performance models (`VrfSysCurve` typed curves or
  rating-resolved `MultispeedStages`), mode arbitration with a `300 s` reversal
  lock, `WaterFilling`/`PriorityOrder`/`ProRata` capacity allocation, shared
  crankcase and `150 W` pan-heater parasitics, EnergyPlus terminal-sum
  autosizing, and fail-closed v1 validation. Python adds the strictly typed
  `MSHPOutdoorUnit`, `MSHPHead`, and `MultiHeadMiniSplit` constructors,
  `multi_head_stage_table(name)` on `DwellingBlueprint`, `DwellingBlueprintRef`,
  and `Dwelling`, zone-scoped `ControlSignal` and `Signal` constructors
  (`ideal_capacity_for_zone`, `zone_thermal_setpoint`,
  `zone_thermal_setpoint_delta`, `zone_mode_override`), and the five optional
  multi-head `ZoneMetrics` fields (`hvac_electric_kwh`,
  `hvac_heating_delivered_kwh`, `hvac_cooling_delivered_kwh`,
  `unmet_heating_kwh`, `unmet_cooling_kwh`). The composite meters separate
  HVAC heating and cooling end uses whose channel powers sum to the equipment
  meter, and defines per-zone multi-head output columns at minimum verbosity 9.
  Live add and replace of a composite fail closed with
  `HaresEquipmentError` before any mutation; blueprint add and live removal
  are supported, including after metrics recording starts. The composite
  exposes its declared HVAC controller metadata and rejects active remote DR on
  a non-addressable unit, labels its end use by its active mode for
  `ByEndUse` dispatch and live observations, persists controller metadata and
  per-head configured bands in its version 2 equipment checkpoint, wires
  `defrost_capacity_reduction_factor`, and rejects inert `stage_shrs`,
  flow-fraction curves/bounds, positive `resistive_defrost_zone_fraction`,
  and nonzero `defrost_power_w` fail-closed. Zone-scoped ideal capacity is
  signed (positive heating, negative cooling), and dispatch priority is
  tracked independently per head zone across passes.

- Changed: multi-zone `metrics_from_table` requires every modelled zone's
  `Temperature - {label} (C)` column (report verbosity 2+) and, for each
  conditioned zone with a declared setpoint axis, at least one scheduled or
  runtime setpoint column for that axis (all per-zone setpoint columns are
  emitted from verbosity 7); missing required columns raise
  `HaresSimulationError` naming the zone, label, and minimum verbosity.
  `rows_with_partial_setpoint_data_fraction` now aggregates every scored
  setpoint chain/axis once per row and is `None` when no scored setpoint
  surface is configured. `ZoneMetrics.__repr__` formats optional metrics as
  Python floats or `None`. A manifest zone may declare
  `conditioning = "conditioned"` only when its kind is `indoor`; conditioned
  attic, garage, or foundation manifest zones are rejected at validation.

- Added: multi-zone conditioned spaces and floating unconditioned indoor
  rooms. HPXML v4.2 `<Zones>/<Spaces>` declarations and the shared canonical
  `ZoneManifest` sidecar (`schema_version = 1`) declare multiple modelled
  zones, multi-layer inter-zone partitions, Brown and Solvason doorway
  buoyancy mixing with the sharp-edged `C_D = 0.60` coefficient, per-zone
  simultaneous design-day HVAC autosizing, and explicit per-zone HVAC,
  occupancy, load, and ventilation bindings that fail closed when ambiguous or
  missing. Inter-zone partitions keep their full reduced multi-layer RC stack
  with dual-face convection, longwave, solar, TARP, and diagnostic wiring and
  never take the same-zone adiabatic party-surface cut; floating unconditioned
  indoor rooms participate in interior exchange without claiming a conditioned
  role. Doorway mixing composes exactly with the full-column Woodbury thermal
  operator and the simultaneous moisture M-matrix solve, and the joint
  `K x K` ideal-HVAC solve reuses the step factorization for every
  conditioned zone target. Per-zone outputs and `ZoneMetrics` (with
  `worst_zone_unmet_load_hours`, area-weighted summaries, and floating-zone
  exclusion) describe each zone by canonical key; Kiva 2D ground domains are
  planned per connected foundation group under multi-zone routing while
  programmatic `Floor` boundaries and BESTEST keep the legacy driver.
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` moves from `10` to `11` and
  `CHECKPOINT_VERSION` from `41` to `43` to persist sorted doorway mixing
  records, per-zone mechanical ventilation flows, the live ventilation
  roster's shared balance and direction, the per-zone metrics plan and
  accumulators, and the multi-head per-zone metric inputs and accumulators,
  with the pinned schema digest re-pinned and fuzz checkpoint seeds refreshed.
  Multi-zone ventilation fans obey one fan per zone, one shared
  balance/direction/recovery configuration, and at most one heat-recovery fan
  at assembly and on live equipment add or replacement (the evicted fan is
  excluded from the surviving roster). Live fan additions, removals, and
  replacements atomically reconcile per-zone flow and shared recovery state,
  updating the affected full-column couplings in place without
  re-discretizing the recovery-independent scheduled-flow variants. Variants
  bake the unrecovered conductance basis once, and recovery effectiveness
  rides the coupling, so live bypass or defrost derating stays consistent
  with a freshly constructed solver and with snapshot restore.
  `HARESFS\0 ENVELOPE_VERSION` advances from `3` to `4` and the standalone
  runtime sidecar version advances from `1` to `2` for the zone-scoped
  control-signal vocabulary; no additional per-equipment
  checkpoint version changes for multi-zone state. Single-zone inputs keep
  the legacy scalar solver path; their Python step keys follow the label
  migration recorded below.
- Added: file-free external weather and one-shot per-tick weather injection
  across Rust and Python. `WeatherInput::External(ExternalWeatherConfig)`
  constructs a dwelling from an explicit `SiteLocation`, an
  `AnnualClimateSummary` (annual mean temperature, half-swing amplitude,
  required annual mean wind speed, conditional `ashrae_622_wsf`, optional
  ground phase day and sky model), and an optional assembly-only
  `initial_weather` `WeatherTick`; external weather supports disabled warm-up
  only, and `Fleet.simulate` and `resample_weather` refuse it fail-closed
  before mutation. `WeatherTick` carries the seven required observations plus
  optional authoritative `pressure_kpa`, `dew_point_c`, `sky_temp_c`, and
  `opaque_sky_cover`; supplied `dew_point_c` is the single authoritative
  moisture input (humidity ratio derives from it, it is preserved verbatim,
  and `outdoor_rh_frac` is not reconciled), with omitted fields derived from
  the site ISA pressure and configured sky model, physical validation matching
  the weather parsers (including the 1e-9 C dew-point-over-dry-bulb rounding
  allowance), and exact zero-skew UTC epoch checks independent of DST.
  `Dwelling.step`, `SteppableFleet.step`, and
  `SteppableFleet.step_into_buffers` accept an optional one-shot `weather`
  argument (a `WeatherTick`, per-premise ticks on the fleet, or a
  `WeatherBatch` of C-contiguous `float64` channels copied allocation-free per
  step into a reusable Rust scratch buffer with the GIL held, rejecting `bool`
  timestamps and overlapping buffers); `SteppableFleet` validates the whole fleet before any premise
  mutates and exposes `SteppableFleet.current_timestamp_unix_s(dwelling_index=None)`
  and `SteppableFleet.aligned_current_timestamp_unix_s()`, and
  `Dwelling.current_timestamp_unix_s()` reports the dwelling's current
  step-start UTC epoch. Python exports the typed `SiteLocation`,
  `WeatherTick`, `WeatherBatch`, `AnnualClimateSummary`, and
  `ExternalWeatherConfig` classes, `ParsedWeather.from_external`, and
  `ParsedWeather.is_external`. `DwellingCheckpoint` adds
  `last_external_weather` under `CHECKPOINT_VERSION` 44 (re-pinned schema;
  version 43 and older checkpoints are rejected; the physics-profile change
  above advances the final release schema to 45) so tick-driven restores
  rebuild `latest_env`
  bitwise without reusing the historical tick as the next step's input;
  the thermal snapshot schema is 11 and `HARESFS` envelope version
  is 4. Any one-shot weather tick, including a file-backed override,
  refuses replay export even with a recorded script because the manifest
  carries no tick history. Exact file-row parity requires the row's dew point
  plus effective pressure and sky temperature where applicable; non-tick
  channels remain external defaults and climate models.

- Added: bounded lazy sub-minute weather and forcing evaluation supporting
  `dt = 1 s`. Hourly-to-sub-hour weather uses shared lazy hourly blocks (four
  900-row slots per grid), surface-independent forcing switches to bounded
  lazy forcing blocks when its eager estimate exceeds 32 MiB, generated
  default schedules stay compact at 3600 s and upsample by holding rows, and
  DST tails use a bounded single-flight cache; explicit eager materialization
  remains behind the checked 64 MiB weather and 32 MiB forcing limits. The
  canonical interpolation, solar, psychrometric, schedule, and mains values
  are unchanged across resolutions.

- Added: `SteppableFleet` whole-fleet weather stepping with
  `FleetWeather::{None, Broadcast, PerPremise}` across `step_with_weather`,
  `step_into_with_weather`, and `step_batch_into_with_weather`, including
  failed-dwelling isolation, mixed-offset per-premise support, atomic
  preflight rejection without latching `terminal_error`, no added steady-state
  allocations over the existing step paths, and a fail-closed refused
  external-weather `Fleet::simulate`.
- Fixed: the StarMesh exact-T^4 interior longwave enclosure excludes
  conditioned same-zone internal-mass surfaces to match the radiation star,
  while internal mass keeps its TARP convection projection. Synthetic
  EPW-backed site fields report weather-file provenance, generated clear-sky
  weather and metadata follow the declared site override (an override without
  `utc_offset_h` resolves the offset from coordinates via timezone lookup and
  evaluates clear-sky solar at the resolved local standard time, with Denver
  only as the fallback site), non-finite ground temperature overrides fail
  closed for both weather suppliers, and an inter-zone exterior solar
  absorptance override fails closed under StarMesh.

- Changed: window heat-gain diagnostics now include the dynamic ISO 15099
  interior convection and exact-T^4 interior longwave corrections at the
  committed glass and zone temperatures, and massless Kiva ground drivers
  include the corrected window-glass source in their implicit interface solve.
  Eleven affected golden manifests re-captured cleanly with `git_dirty=false`;
  `resstock_2025_fleet` is unchanged, and both `compare-all` lanes pass.

- Fixed: a failed atomic thermal resolve restores the pre-prepare site
  pressure and solved window-zone humidity as well as the checkpointed thermal
  state, and zero-emissivity interior radiation enclosures validate and disable
  radiative exchange instead of being rejected.

- Fixed: negative window-zone humidity is rejected at solver construction and
  solver environment entry points, and inter-zone exterior overrides no longer
  change convective roughness or local wind on the adjacent-zone face.

- Changed: the thermal envelope now closes its exterior and interior surface
  balances with the corrected exterior longwave balance, exact-T^4 StarMesh
  interior longwave radiation, unified two-sided TARP interior convection on
  every conditioned RC surface, and dynamic ISO 15099 interior window
  convection at the unified 0.84 emissivity. The live window skin solve keeps
  its exact output with the cheaper shared safeguarded-Newton kernel, and the
  lightweight BESTEST timber floors carry the standard 650 kg/m3 and
  1200 J/(kg K) properties. All twelve golden manifests re-captured cleanly
  with `git_dirty=false` and compare bitwise identical in the default and
  `-F dst` lanes; the numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes".

- Changed: the ten active BESTEST fixtures now declare the ASHRAE 140
  Section 7 conformance contract: a raised `Outdoor` floor with zero underside
  solar and wind, `0/0` underfloor insulation, `Rough` exterior textures, the
  Table A1-1 site metadata, and a non-leap 2023 typical year of 8760 hourly
  steps. Re-measured on that contract, Case 195, 600, 650, 900, 920, and 950
  annual loads, the Case 600FF and 900FF temperatures, and all 15 evaluated
  Annex A3 rows are inside their unchanged bands; Case 600 and Case 900 heating
  and the Case 900FF minimum moved inside their Annex B8 bands, while at that
  measurement Case 640 heating energy was 2747.274 kWh against the unchanged
  2682 kWh ceiling (+65.274 kWh). The Case 640 morning recovery ramp below
  subsequently brings it inside the band. No band, tolerance, fixture U-factor
  or SHGC, timestep, or schema version changed at that step
  (`CHECKPOINT_VERSION` 44 at that measurement; later advanced to the final
  release schema 45 by the physics-profile change above,
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` 11, `ENVELOPE_VERSION` 4).

- Added: synthetic dwelling `[setpoints]` tables accept
  `heating_ramp_hours` to ramp a declared hour's heating setpoint linearly
  from the previous hour's endpoint to that hour's endpoint, resolving each
  step against its end time through a per-step canonical `heating_setpoint`
  schedule column. The declaration requires the 24-element
  `heating_schedule_c`, rejects duplicate or out-of-range hours, disabled
  endpoints, and timesteps coarser than one hour, and corrects the start-hour
  building profile value so a run beginning inside the ramp starts on the
  ramp. `Ideal HVAC` consumes the canonical heating and cooling setpoint
  schedule columns like the standard equipment classes, and replacing a
  daily-profile setpoint source with a schedule column clears the profile's
  companion hour-0 constant.

- Changed: `tests/fixtures/bestest/640.toml` steps at 900 s and declares the
  ASHRAE 140 Section 7.2.2.1.4 linear 07:00-08:00 setback recovery ramp.
  Case 640 annual heating energy is 2676.354 kWh inside the unchanged Annex
  B8 [2403, 2682] kWh band, every active BESTEST metric sits inside its
  unchanged band, and the out-of-band `drift_baseline` bypass is retired.
  The declared Fast profile-validation envelope was re-measured against the
  updated Corpus A fixture.

- Added: the opt-in additive combination for unbalanced scheduled ventilation.
  A synthetic `[ventilation]` table accepts `combination = "quadrature"` (the
  default, unchanged OCHRE Pythagorean combination) or `combination =
  "additive"`, exposed as `ScheduledVentilationCombination` and forwarded to
  `MechanicalVentilationParams::scheduled_combination`; the additive form sums
  the fan flow with infiltration and natural ventilation as ASHRAE 140 Section
  7.2.2.1.5 specifies, leaves the component conductances unscaled, and leaves
  balanced ERV/HRV recovery untouched. Cases 650 and 950 declare it.

- Added: optional exterior-face overrides on a `hares_input::Boundary` through
  `BoundaryExteriorOverride` (separate solar absorptance and emittance,
  convective roughness, and local wind factor), with fail-closed validation
  and the synthetic boundary keys `exterior_solar_absorptance`,
  `exterior_emittance`, `exterior_roughness`, and `exterior_wind_factor`.
  Absent fields keep the boundary's shared optics and the material and terrain
  defaults. The raised-floor BESTEST boundaries declare the override.

- Added: `ThermalSolver::restore_state_with_environment` stages a checkpoint's
  site pressure and solved zone humidity before restoring thermal state, so an
  immediate post-restore ideal-capacity solve stays bitwise identical; plain
  `restore_state` keeps the construction-time dynamic-window environment.
  Legacy snapshot payloads saved before the dedicated window-glass input
  columns migrate on restore by zero-filling the new slots and shifting later
  coupling indices, with fail-closed validation unchanged.

- Added: an explicit, opt-in EnergyPlus-parity Kiva soil capacity mode through
  `overrides["envelope"]["soil_capacity_mode"] = "energyplus_parity"` (default
  `"physical_hpxml"`). It overrides only the soil volumetric heat capacity to
  the pinned OpenStudio-HPXML `BaseMaterial.Soil` values written into
  ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs
  (`1842.3 * 418.7 = 771,371.01 J/(m^3*K)`, not the EnergyPlus IDD object
  defaults) while retaining the HPXML soil conductivity; the physical HPXML
  `k / alpha` default, the numeric
  `soil_volumetric_heat_capacity_j_m3_k` override, default trajectories and
  wire bytes, and the checkpoint, thermal snapshot, and envelope schema
  versions are unchanged. Combining the parity mode with the numeric capacity
  override fails closed naming both fields, and unknown mode tokens fail
  closed at assembly.

- Changed: replay `overrides.json` loading rejects duplicate object keys at
  every depth, reporting the offending key instead of silently keeping the
  last value.

- Fixed: Python step dictionaries now key zone temperatures by the canonical
  ZoneMap label (`Temperature - Indoor (C)`, `Temperature - Attic (C)`, or a
  multi-zone unique display name/canonical key) instead of the dead
  `zone_id.0 == 0` branch that emitted `Temperature - Zone_1 (C)` for the
  first zone. `Dwelling.step()`, the batch step, and `SteppableFleet.step()`
  share one dwelling-owned label cache, so Python and Rust output labels
  agree. Callers reading `Temperature - Zone_1 (C)` must read
  `Temperature - Indoor (C)`, and a legacy attic zone's former
  `Temperature - Zone_2 (C)` key must read `Temperature - Attic (C)`.

- Added: Python multi-zone configuration and read-back.
  `DwellingConfig`, `Dwelling.from_hpxml`, and
  `DwellingBlueprint.from_hpxml` accept `zone_manifest` as a file path,
  inline TOML/JSON string, or `ZoneManifestDict` mapping normalized through
  the canonical `ZoneManifest` schema, and `DwellingConfig.zone_manifest`
  reports its retained source. `Dwelling.zones` returns `ZoneInfoDict`
  entries with each zone's id, key, display name, kind, conditioning, floor
  area, volume, and primary legacy alias;
  `RunMetrics.zone_metrics` and `RunMetrics.worst_zone_unmet_load_hours`
  expose per-zone and summary comfort metrics as typed `ZoneMetrics`
  objects, and `FleetResult.zone_metrics` nests them by building id and zone
  key without altering the fleet tables. Duplicate building ids carrying
  metrics fail that read-back rather than overwriting one home's records.

- Changed: Python equipment wrappers reject Python `bool` for integer ID
  keywords (`zone_id`, `electrical_bus_id`, `backed_buses` elements, and
  `boiler_loop_id`), equipment/port declaration IDs, `StepPorts` write IDs,
  and non-HVAC zone signal IDs with `TypeError` instead of coercing
  `True`/`False` to `1`/`0`. Real integers
  and `None` on optional keywords behave as before, and the checkpoint,
  thermal snapshot, envelope, and equipment schema versions are unchanged.

- Added: versioned, machine-readable run model metadata on `RunResult`:
  `capability_flags` (the active model corrections derived from the run's
  resolved model and equipment roster: 2D Kiva or retained ISO 13370 ground
  coupling, envelope RC layer split and band-limited ladder, and HVAC
  load-to-setpoint control) and `model_validity` (each correction's
  applicability state and the overall validity scope, metadata contract
  version `1`). Rust exposes both records with `serde::Serialize`; Python
  exposes `CapabilityFlags`, `ModelValidity` and `ModelCorrectionValidity`
  handles. Existing `RunResult` fields and serialization are unchanged, and
  no physics results, golden outputs, validation bands or wire/envelope/
  checkpoint versions move.

- Added: opt-in first-law equipment state continuity across live replacement.
  `StateTransferPolicy::{Fresh, Preserve}` in Rust and keyword-only
  `transfer_state=False` on `Dwelling.replace_equipment` in Python default to
  fresh initialization. `Preserve` transfers the evicted unit's validated
  physical state before the roster commits: a storage water heater carries its
  volume-weighted mean tank temperature and draw schedule positions, a battery
  carries stored energy and pack state while conserving joules across a
  capacity change with a fresh degradation anchor, an EV carries its pack and
  DER state while adopting the replacement charger hardware, an HVAC unit
  carries its thermostat setpoints and setpoint schedules while resetting its
  equipment-local cycle, defrost, startup, and lockout timers, and a cooking
  range or clothes dryer carries its active cycle clock proportionally with
  the donor's random-stream position and event-schedule cursors. During equipment
  replacement, changed seeds rebuild built-in battery-management and EV-driver
  actors on either policy, but those actors take over only under `Preserve`; an
  unchanged seed with a surviving target keeps the existing actor under either
  policy. Mid-run new EVs seed their fresh driver from the joining equipment, and
  unsupported, cross-domain, invalid, chemistry-change, infeasible-SOC,
  latched-trip, or incompatible-setpoint replacements fail closed with the
  dwelling unchanged. The default `Fresh` path matches the prior replacement
  contract. Global checkpoint, thermal snapshot, and filesystem envelope
  versions are unchanged.

- Added: live duct distribution read-back and duct sealing on `Dwelling`.
  `Dwelling.duct_distribution(name)` returns the full resolved distribution
  (mode, effective DSE, split fractions, leakage, R-values, conductances, and
  optional dynamic ASHRAE 152 fallback),
  `Dwelling.update_duct_sealing(name, ...)` updates one ducted unit atomically
  and returns its `effective_duct_dse()` verbatim (the static served fraction,
  `1.0` for a live dynamic-duct unit, or the legacy effective DSE), and
  atomic `Dwelling.seal_all_ducts(...)` updates every ducted unit and returns
  the changed count. A dynamic-duct R-value update recomputes the matching
  duct conductance from the updated insulation, sealing and unsealing extend
  the live thermal and humidity ports monotonically, and checkpoint restore
  rebuilds those ports. Furnace, air-conditioner, and heater checkpoints
  persist a postcard-safe duct snapshot at versions 6, 9, and 10 (the cooler
  wrappers forward the air-conditioner version) while `CHECKPOINT_VERSION`,
  `THERMAL_SNAPSHOT_SCHEMA_VERSION`, and `HARESFS\0 ENVELOPE_VERSION` stay
  unchanged. Python exposes typed `DuctDistributionDict` and
  `DuctDistributionModeName` read-back.

- Added: dedicated `PortableHeater` equipment and the registered `"Portable
  Heater"` equipment spec. The plug-in resistance heater applies a pure
  impedance voltage-squared response, converts all served electric input to
  convective and radiant internal gains, and supports local thermostat,
  one-shot power-setpoint, sticky mode, load-fraction, and immediate
  power-limit control with deterministic precedence. It remains outside
  central HVAC planning, operable-window interlocks, and seasonal HVAC
  efficiency accounting, books energy under plug loads, and has a versioned
  equipment checkpoint. Python blueprint and live add/replace accept the
  typed wrapper. Global checkpoint, thermal snapshot, and filesystem envelope
  versions are unchanged.

- Fixed: the sub-300 s HVAC cycling controller, with every real HVAC class now
  running the solver-driven load-to-setpoint path at every timestep. Air
  conditioners, room ACs, air-source, mini-split, ground-source, and
  water-source heat pumps (GSHP and WSHP heating and cooling previously fell
  through timestep and speed-count routing heuristics), furnaces, boilers, and
  baseboards invert the thermal solve's setpoint capacity into a part-load
  ratio through their own staging rules at every resolution. The former
  proportional-band runtime fraction and its sign-inverted netted
  internal-gain correction, which produced permanent setpoint droop below
  300 s and a discontinuous jump at 300 s, are retired. A latched call starved
  of a solver request runs full duty through its staging rule in every speed
  mode, and cooling counts `ideal_capacity_unsolved_steps` instead of failing
  silently. An arrived zero or wrong-sign request is an authoritative off
  step, and heating engages from the thermostat deadband when an arrived
  request needs it. The one exception is a heating-forcing `ModeOverride`
  (`Heating`/`On` for simple heating; `HeatingHP`/`HeatingER`/`HeatingHPAndER`
  for heat pumps): a zero or wrong-sign request there means no solved request
  arrived, so the forced full-duty fallback runs and the delivery predicate
  and preview report it. Non-heating overrides do not create that exception:
  an arrived zero or wrong-sign request still holds the unit off. The boiler
  circulation pump scales with the step's duty
  cycle at every resolution instead of the former contactor-style full draw
  while firing below 300 s, and the solver feedback actor stops emitting dead
  `NonHvacZoneInput` signals to every cycling unit on every step (the 900 s
  dispatch capture drops from 7 to 3 signals; the signal stays available to
  custom equipment and remains a documented no-op for built-in HVAC).
  `ControlSignal`, capability bits and validation, the checkpoint version
  (`40`), the thermal snapshot schema (`9`), the per-equipment checkpoint
  versions, and the fleet envelope version (`3`) are unchanged. Measured on
  the default path: the 60 s delivered energy sits within 1 percent
  of the 900 s energy on the six-hour heating and cooling resolution sweeps
  with no 240-to-300 s cliff (0.075 and 0.038 percent), the 60 s OCHRE parity
  conditioned-zone mean absolute error measures between 0.065 and 0.081 C on
  the affected fixtures with references regenerated on OCHRE's ideal
  load-to-setpoint path (about 1.05 C against the old bang-bang references),
  eleven of the twelve golden manifests are 0-ULP unchanged, and the paired
  benchmark gate pairs all 131 benchmarks with no confirmed regression. The Kiva
  `initialize_from_weather_history` spring and summer start defect is repaired
  by the Kiva ground-domain change below. The numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes".

- Added: unified typed equipment lowering and transactional live roster
  mutation. `BlueprintEquipmentInput` and `EquipmentInput` accept every typed
  HVAC, water-heater, and appliance config wrapper, and
  `DwellingBlueprint.add_equipment` / `remove_equipment` /
  `remove_equipment_by_end_use` plus live `Dwelling.add_equipment` and typed
  `Dwelling.replace_equipment` share one preparation pipeline for defaults, DX
  resolution, autosizing, fluid-loop allocation, schedule injection, identity
  assignment, and atomic rollback. `GSHPHeater`, `GSHPCooler`, `CookingRange`,
  and `ClothesDryer` join the typed Python equipment wrappers; `ASHPHeater`
  and `MSHPHeater` expose `cop`, `hp_lockout_temp_c`, and
  `er_lockout_temp_c`; `GasWaterHeater`, `ElectricResistanceWH`, and
  `HeatPumpWH` expose `ua_w_per_k` and `jacket_r_value_m2_k_w` and report the
  configured values in the resolved-parameter read-back. Live roster changes
  reconcile surviving schedule columns and shared wet-appliance hot-water
  draws, revert or re-pair shared forced-air blower design airflow across every
  mutation entrance, size heating, cooling, and water-heater capacities against
  the assembly reference, resetting the reference clone's runtime warm starts
  to their assembly values, preserve configured heat-pump lockout, backup, and
  compressor-fraction telemetry, and retain fluid-loop temperatures only for
  loops whose fluid type is unchanged. Post-step port extension stays
  monotonic, report schemas stay frozen while metrics and end-use accounting
  evolve, and equipment identity assignment fails closed at `u32::MAX`.
  Checkpoints restore onto the same equipment roster, port layout, and
  report/metrics layout they were saved with; reconstruction onto a different
  roster or output layout is not supported.
  `CHECKPOINT_VERSION` (`40`), the per-equipment checkpoint versions,
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`9`), and `HARESFS\0 ENVELOPE_VERSION`
  (`3`) are unchanged. The numeric log is in [docs/python.md](docs/python.md)
  under "Numeric changes".

- Added: compact 2D Kiva ground domains for HPXML slab floors and below-grade
  foundation walls. One deterministic `GroundDomain2D` is built per connected
  foundation group (`L_p = A / P_exposed`, 40 m adiabatic far field and deep
  boundary, graded mesh from 0.2 m, preallocated Peaceman-Rachford ADI and
  Thomas scratch) and couples two-way to the dwelling RC network with an
  equal-and-opposite exterior-face flux applied only on a committed integrate,
  with bitwise rollback on failure. Slabs and below-grade walls keep their real
  concrete, carpet, whole-slab insulation, and typed wall layers with no ISO
  `r_fictitious` or `z_eq`; programmatic `Floor` boundaries and BESTEST stay on
  `GroundDriver::LegacyKusuda` and the ISO 13370 functions remain analytical
  oracles. Soil defaults to the physical HPXML conductivity and diffusivity
  (`rho * cp = k / alpha`), and the reserved
  `overrides["envelope"]["soil_volumetric_heat_capacity_j_m3_k"]` override
  accepts a finite positive number on both `Dwelling` and `DwellingBlueprint`,
  failing closed on `null`, non-numeric, non-finite, zero, or negative values
  and rejecting every invalid value through both Python construction paths.
  One `GroundDomain2D` has one burial depth. Connected walls must agree on
  one burial depth and connected slabs without walls must agree on one burial
  depth, both within a machine round-off envelope; wall-wall and slab-slab
  conflicts fail closed at assembly. A connected slab whose resolved burial
  depth matches the uniform wall depth times `min(1, wall length / exposed
  perimeter)` is accepted as the parser's walkout dilution; any other
  wall-slab depth mismatch fails closed naming the wall, slab, both depths,
  and the expected depth. When walls are present the single domain uses the
  maximum of the uniform wall depth and all slab depths; explicit
  per-member-depth Kiva domains remain future work. Domains initialize from
  the dwelling's daily weather history or the explicitly labeled approximate
  harmonic fallback for non-annual weather, and non-annual histories also
  emit one structured `WarningLog` entry naming the day count and fallback.
  The public `ThermalSolver::refresh_prepared_port_inputs` and
  `refresh_prepared_port_inputs_retaining_late_delta` methods now return
  `Result<bool, HaresError>` so a failed cross-source Kiva driver solve is
  reported instead of silently leaving a stale driver; cross-source refresh
  stages the updated background atomically, and
  `solve_ideal_capacity_for_target` re-solves the coupled Kiva driver columns
  after a non-zero late-arrival delta and routes a refresh failure into its
  existing degraded fallback. `Dwelling.resolved_model()` reports
  `"Kiva 2D slab"` and `"Kiva 2D foundation wall"` with the real layers.
  `THERMAL_SNAPSHOT_SCHEMA_VERSION`
  advances from `9` to `10` and `CHECKPOINT_VERSION` from `40` to `41`; the
  air-conditioner and heat-pump-heater per-equipment checkpoints advance from
  `9` to `10` and `10` to `11` to persist `startup_reset_count`;
  `ThermalSnapshot` serializes soil temperatures and pending interface state in
  construction order with fail-closed validation: in JSON the ground-domain
  temperature vectors are packed little-endian `f64` bit patterns in padded
  standard base64, while the postcard and schema-reflected encodings keep plain
  `Vec<f64>`, and older checkpoints are rejected at load with no migration
  path. The hot step stays allocation-free;
  normalized one-dimensional ADI factors are cached on the exact timestep and
  boundary bits, the step solves in temperature differences, and
  weather-history initialization uses a pure-Rust banded Cholesky factorization
  that reuses one call-local scratch across all five solves, evaluates the
  residual with the five-point stencil and reciprocal pivot scaling, and runs
  a damped Newton grade linearisation whose outer-iteration count is reported
  on `InitializationReport`, and a single-domain
  release step skips the per-step ground backup copy while keeping atomic
  rollback on failure. Measured medians are 0.72 microseconds
  for `kiva_2d/adi_step`, 0.92 microseconds for `kiva_2d/adi_step_basement`,
  and 0.26 milliseconds for `kiva_2d/init_weather_history`. The full
  interleaved screen round pairs 131 benchmarks with 0 regressions and 0
  screen flags; the 3 new `kiva_2d` benchmarks are unpaired against base.
  Host glibc 2.39 sensitive 3-round medians are `single_building/1_year`
  1.138 (rounds 1.138, 1.145, 1.123; median within the 1.15 local guard),
  `single_building/30_day` 1.118, `fleet_snapshot/json_snapshot/10` 1.068,
  and `fleet_snapshot/json_snapshot/500` 1.020. CI image glibc 2.43 paired
  runs give `fleet_snapshot/json_snapshot/500` 1.017 median across 10 rounds
  (range 0.944-1.103) and `json_snapshot/100` 1.119 across 3 rounds. A host
  glibc 2.39 3-round `json_snapshot/100` check saw two allocator-trim
  outliers (1.290, 1.304, then 1.024), while fixed 10-round medians remained
  1.085 on host glibc 2.39 and 1.102 under glibc 2.43, reflecting
  per-process glibc trim/page-fault sensitivity in single rounds. Every
  other measured median remains within the standing 1.20 gate with no
  accepted-ratio exemptions and the local 1.15 guard unchanged.
  Duct-loss diagnostics now follow the active delivery direction: `HVAC Duct
  Losses (W)` is a nonnegative loss magnitude clamped at zero on a net gain,
  and `Duct Loss Heat Gain - Indoor (W)` is signed by heating or cooling and
  zero when duct-zone exchange assists the active delivery direction (duct
  heat gain to the airstream in heating, or duct heat removal from the
  airstream in cooling). A smaller duct-zone
  heat gain no longer hides a larger net loss elsewhere in the delivery, while
  the physical exchange remains in the duct-zone energy balance.
  Weather-history initialization uses an annual-mean dry-bulb deep-ground
  steady baseline plus four 30-day block-averaged lead-in steps with a
  seasonal indoor boundary temperature covering `start_day - 120` through
  `start_day`, repairing the spring and summer start cooling collapse. All 12
  golden manifests pass `compare-all` in the default and `-F dst` lanes after
  recapturing the 10 moved manifests cleanly from a
  clean committed tree with `git_dirty` false (`fleet_same_offset_300s` and
  `resstock_2025_fleet` stay bitwise identical); all 13 Rust parity fixtures,
  BESTEST, and the Python
  OCHRE parity suite (20 passed, 7 strict xfails) pass, with `cz6b_resistance_res_wh`
  moved from wide relative bands (`23.1/21.9%`) to a tightened 2 percent
  two-sided `RecordedDivergence` lock while the other 2 percent locks and
  margins are unchanged. The post-repair 42-home `DSE = 1.0` EnergyPlus Tier
  1B comparison scores 38 of 42 homes `ok`, matching the base count, with the
  same 4 pre-existing adapter failures remaining unscored; `bldg0005659` is
  restored to `ok`, all 37 previously scored homes are unchanged from the
  prior branch head, and research findings fall from 40 to 11 across all 42
  homes (36 to 9 on the 37 previously scored). Delivered cooling residual
  versus EnergyPlus moves from -17.19 to -1.60 percent, net electric from
  -6.71 to -2.61 percent, full RMSE mean from 0.545640 to 0.505634 kW (31
  improved, 7 worse), and mean absolute NMBE from 7.96 to 3.40 percent.
  Delivered heating aggregate bias moves from +0.41 to -4.84 percent (+0.28
  to -4.87 percent on the 37 previously scored homes) while per-home heating
  mean absolute error improves from 36.05 to 22.88 percent; the heating
  median abs error moves from 9.60 to 10.91 percent, and 7 homes have higher
  full RMSE. Both canonical NIST NZERTF Year 1 and Year 2 fixtures initialize
  and run with converged warmups and zero health counters: Year 1 HVAC moves
  from 3227.253 to 3289.066 kWh (+1.92 percent), Year 2 HVAC from 3643.761
  to 3583.448 kWh (-1.66 percent), and Year 2 dehumidifier from 589.686 to
  403.030 kWh (-31.65 percent). Indoor 20-probe RMSE rises from 0.8286 to
  0.9462 C (Year 1) and from 1.0335 to 1.1217 C (Year 2), increasing the
  pre-existing warm bias by about 0.11 and 0.10 C.
  Exact physical-soil versus cached `in.idf` soil capacity attribution remains
  recorded for `bldg0000644`, `bldg0008423`, and `bldg0049018`. The numeric
  log is in [docs/python.md](docs/python.md) under "Numeric changes".

- Fixed: dynamic duct thermal and airflow physics, direction-aware
  duct-zone exfiltration, and the corrected static ASHRAE 152 fallback.
  Ducted HVAC equipment now parses `<DuctEffectiveRValue>`, accumulates exact
  per-duct `area / R_eff` conductance, preserves explicit zero leakage, and
  runs a live coupled duct model over the supply and return plenum, airstream,
  duct zone, mechanical ventilation imbalance, and duct-driven envelope
  infiltration whenever one modeled unconditioned duct zone has complete
  geometry and a known mechanical-flow direction. A pressurized duct zone
  receives no outdoor makeup and a depressurized one receives the exact
  makeup, matching the First Law instead of the EnergyPlus EMS `@Abs(Qducts)`
  shortcut (DIVERGENCES D-066). Static fallback for a modeled duct zone uses
  the no-regain delivery effectiveness for the served zone and splits the
  duct and outdoor remainders without crediting OCHRE's double-counted thermal
  regain (DIVERGENCES D-065); the static climate-station lookup reads the
  dwelling's resolved site coordinates through `DuctConfig`, `GasFurnace`
  passes its configured stage count plus low-stage capacity and airflow into
  the shared initializer, and `ElectricFurnace` passes its configured stage
  count with high-speed fallback for the low-stage values. Multi-location ducts
  warn and fall back to static `Credit` with no modeled duct zone. Dynamic
  ducted heating declares humidity ports, `duct_infiltration_w` is an internal
  telemetry channel, and the dead `seasonal_multiplier` helper is removed.
  `CHECKPOINT_VERSION` (`36`), the per-equipment HVAC checkpoint versions
  (`BASEBOARD` `4`, `FURNACE` `5`, `BOILER` `6`, `AC` `8`, `HEATER` `9`,
  `IDEAL_HVAC` `4`; the live duct sealing entry above advances `FURNACE` to
  `6`, `AC` to `9`, and `HEATER` to `10`),
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`5`),
  `HARESFS\0 ENVELOPE_VERSION` (`3`), `EnvironmentState`, and the Python API
  are unchanged, and the hot step stays allocation-free. Above-capacity
  single-airstream heating requests saturate at the actual reachable delivery
  peak when duct-driven infiltration makes full runtime less effective, while
  supplemental resistance retains its full-on affine backup rule. Restored air
  conditioners and furnaces require freshly prepared duct airflow.
  Return-dominant static `AlreadyModeled` duct splits cap the served share at
  the clamped delivery effectiveness instead of rejecting valid ducts,
  fixed-stage heating and cooling inverses resolve stage PLF bounds and isolate
  clamp, saturation, and mechanical-crossover breakpoints analytically, and
  supply-only and CFIS ventilation fans resolve to the coreless `SupplyFan`
  type with supply-side fan power, no recovery, no bypass, and no defrost
  derating. The numeric log is in [docs/python.md](docs/python.md) under
  "Numeric changes".

- Changed: outdoor opaque envelope surfaces now evaluate live, terrain- and
  height-corrected DOE-2 exterior convection per timestep instead of the frozen
  construction-time exterior film, and per-step infiltration coupling spreads
  over the full zone-input `B_eff` column. The static baseline film is built
  from the site terrain class and each surface's OpenStudio-HPXML/EnergyPlus
  centroid height and annual-average local wind; per step the solver composes
  MoWITT forced convection (windward/horizontal and leeward), dynamic TARP
  buoyancy from the signed tilt and live surface-to-air difference, and the
  material roughness multiplier. Eliminated-skin surfaces solve the exact solar,
  longwave, and convection balance with an allocation-free safeguarded-Newton
  solver using `libm::cbrt`; direct-node surfaces inject the live convection
  delta explicitly. HVAC cold-start thermostat seeding is gated by equipment
  axis so cooling-only units do not seed `Heating` and heating-only units do
  not seed `Cooling`. Window Step-1 decomposition, sky-temperature estimation,
  exterior longwave emissivity, and the checkpoint, snapshot, and fleet
  envelope versions (`36`, `5`, `3`) are unchanged. All 12 golden manifests,
  BESTEST bitwise pins, parity records, the diagnostics snapshot, and public
  physics and solver docs are reconciled with the measured movements.

- Added: persistent HVAC controller capabilities and remote demand-response
  addressability. HPXML 4.x `<HVACControl><ConnectedDevice>` is parsed once
  under `find_hvac_control` (`<IsConnected>` with optional
  `<DemandResponseCapability>`) and propagated to every thermostat-owning
  unit; missing `<ConnectedDevice>` resolves to unspecified metadata,
  `IsConnected=false` to a conventional (never remote DR addressable)
  thermostat, `IsConnected=true` to a smart thermostat with the declared
  addressability, and malformed or contradictory declarations fail closed as
  parse errors while `<ControlType>` and `<CommunicationProtocol>` are
  ignored and line voltage is never inferred. `Dwelling.hvac_controller(name)`
  returns a strict `ResolvedHvacControllerDict` (or `None` for non-HVAC
  equipment); `Dwelling.update_hvac_controller(name, *,
  smart_thermostat=None, line_voltage_controller=None,
  deadband_precision_c=None, remote_dr_addressable=None)` returns whether the
  controller changed; and `Dwelling.update_all_hvac_controllers(*, ...)`
  updates every thermostat-owning unit atomically, validating every target
  before any mutation and returning the changed count. Python `bool` is
  rejected for `deadband_precision_c` with `TypeError`, and the boolean
  keywords accept only actual `bool` values. `ResolvedHvacControllerDict` and
  `TelemetryEquipmentDict` are strict stubs with 100 percent type completeness,
  and `Dwelling.resolved_model()` and `DwellingBlueprint.validate()` carry
  each equipment entry's `hvac_controller` through one shared serializer.
  `Telemetry.dr_non_addressable_signals` and
  `Telemetry.equipment()["remote_dr_addressable"]` expose broadcast DR
  non-delivery and per-equipment addressability; the matching observation
  channels are `dr_non_addressable_signals` and
  `remote_dr_addressable[Name]`. `Dwelling.queue_end_use_control(end_use,
  signal)` exposes the broadcast dispatch path to Python. Live controller
  metadata persists across checkpoints; the six per-equipment HVAC checkpoint
  versions advance (`BASEBOARD` `3 -> 4`, `FURNACE` `4 -> 5`, `BOILER`
  `5 -> 6`, `AC` `7 -> 8`, `HEATER` `8 -> 9`, `IDEAL_HVAC` `3 -> 4`) while
  `CHECKPOINT_VERSION` stays `36`, `Equipment::resolved_parameters()` is
  unchanged, and all golden manifests remain 0-ULP identical in the default
  and `-F dst` runs.

- Changed: active remote demand-response dispatch gates explicitly
  not-addressable HVAC units. Active curtailment is any demand-response signal
  resolving to a level other than `Normal`, where an absent duration is
  indefinite and gated on explicitly not-addressable units; named validation
  and named dispatch fail closed on active curtailment. On equipment that
  otherwise supports the signal, only `DRLevel::Normal` or a zero duration
  passes the addressability gate as a release, while negative durations still
  fail numeric validation, and legacy unspecified controllers keep accepting
  demand response.
  A statically supported, numerically valid broadcast `ByEndUse` active
  demand-response signal skips each explicitly not-addressable HVAC unit as
  structured expected non-delivery, without a warning, without incrementing
  `RunHealth.rejected_control_signals`, and without blocking a later
  lower-priority local comfort control, counting each skipped matched unit in
  the transient `dr_non_addressable_signals` per-step field. Live controller mutation
  changes only metadata and, when named, the configured switching band: solver
  state, RNG, clock, schedules, setpoints, event bands, timers and active
  demand-response state are untouched, and toggling smart connectivity or
  wiring never changes the band. Simple-heating units now track finite
  demand-response durations, and all six HVAC checkpoint restore paths
  validate the decoded controller, band, hysteresis and any duration before
  mutating any field.

- Fixed: pre-thermal non-HVAC port refresh, dual-bound ideal comfort control,
  BESTEST gross wall and terrain geometry, and the transient load-drop-off
  cooling dropout. The dwelling pipeline now refreshes the solver's prepared
  non-HVAC port background to the exact current ports after independent and
  electrical equipment step and re-solves and re-dispatches ideal capacities
  before thermal equipment runs in both the legacy and coordinated pipelines;
  the legacy pipeline retains the previous step's thermal-stage late-arrival
  estimate while the coordinated pipeline clears the stale late delta, so a
  transient appliance turning off no longer overcools the zone past the
  thermostat cut-out and drops cooling for a full step without dropping duct
  and water-heater jacket losses from the legacy ideal solve. The legacy
  Step 1e ideal-capacity solve runs only when the predictive interlock already
  closed the windows; open-window steps defer that solve to the pre-thermal
  refresh, which runs its deferred capacity pass even when the prepared
  background is unchanged and owns the open-window delivery latch that closes
  the windows and re-solves once when ideal delivery is available.
  Both ideal-capacity solves in one prepared step reuse the target-independent
  scalar-tail gain/effective-gain and single-surface floor-buoyancy
  response/fold coefficients through a same-step cache invalidated on prepare,
  integrate, model, or coupling changes, and the heat-pump heater's
  post-dispatch staging refresh advances the compressor availability
  hysteresis that the no-call committing pass skips so a late ideal request
  stages against the same availability state as one arriving before control
  dispatch. Observer
  dispatch captures include the pre-thermal refreshed ideal-capacity signals
  alongside any earlier solve. A
  direct solver caller that does not run the refresh keeps the late-arrival
  netting path. `IdealHvac` resolves both bounds of a non-degenerate comfort
  band in one step, delivering the signed
  capacity of the bound the uncontrolled step would cross, reports the
  operating mode matching the signed delivery, and dynamic-ducted heating
  holds off a step whose duct latent exchange outweighs its sensible
  delivery instead of publishing a negative heating output. The ten active
  BESTEST fixtures declare the gross 21.6 m2 south wall (leaving 9.6 m2 net
  opaque wall after the 12.0 m2 of south windows) and the flat-open rural
  site terrain the standard specifies, and `SyntheticTomlConfig` accepts an
  optional `site_type` selecting the terrain class. The combined tree
  re-measures Case 600 cooling 6064.25 kWh and Case 900 cooling 2332.23 kWh
  inside their Annex B8 bands, Case 650 cooling 5134.54 kWh and Case 950
  cooling 756.98 kWh above their ceilings, Case 600 heating 5410.42 kWh,
  Case 640 heating energy 3460.41 kWh, Case 900 heating 2349.66 kWh, Case 920
  heating 4236.72 kWh, Case 195 heating 4359.94 kWh, Case 395 heating
  4935.94 kWh and cooling 15.76 kWh, Case 600FF peak 67.15 C and minimum
  -13.56 C, and Case 900FF peak 43.10 C and minimum -0.12 C. The rebuilt
  42-home EnergyPlus Tier 1B oracle shows the transient cooling-dropout
  explosion across the evaluated ResStock homes eliminated (for example
  bldg 2344 from 172 to 0 and bldg 3243 from 164 to 0 one-step dropouts) and
  26 of 38 evaluated homes improving 15-minute electric RMSE relative to the
  prior branch head, with no new systematic annual heating or cooling bias.
  Eleven frame and fleet golden manifests are re-captured cleanly with
  `git_dirty=false` under default and `-F dst` `compare-all`;
  `resstock_2025_fleet` stays bitwise identical.

- Fixed: the thermal step couples its state-dependent conductances exactly
  through the discrete operator, and the ideal-capacity solve nets the
  current step's non-port environmental zone-column injection. Infiltration,
  natural ventilation, the scheduled-ventilation residual, and the linearized
  exterior longwave conductance of `rad_frac == 0` surfaces ride
  `ColumnCoupling` records applied through a full-column Woodbury
  exponential-backward-Euler operator, replacing the zone air row's post-step
  diagonal blend that left every surface row integrating against a partially
  coupled air node within the step. The zone air balance closes to
  `zone_air_balance_residual_w < 1e-10 W` on the coupled and legacy paths
  alike, zero-coupling steps keep the previous bitwise path, and the
  coarse-timestep (3600 s versus 300 s) load contraction shrinks
  (the committed-fixture drift measures `+0.13` percent winter heating and
  `+0.87` percent summer cooling, within the 2 percent bound).
  `solve_ideal_capacity_for_target` now
  also subtracts the window solar, exterior-skin, and interior script-F
  longwave written onto the zone sensible column by the step's input build,
  plus the current step's non-HVAC port input vector (the prepare build's
  convective, radiant, and shortwave port contributions across every input
  column, less the HVAC categories, and the previous integrate's late-arrival
  delta including late radiant and shortwave surface injections), so sunlit
  conditioned zones and prepared or late equipment gain ramps land on their
  target (the 14-day BESTEST sweeps stay within the unconditional 5 percent
  bound; worst Case 640 heating drift is 3.54 percent). The ideal controller
  resolves both comfort bounds through the dual-bound band solve so a mid-band
  step crossing either bound delivers the matching signed capacity instead of
  free-floating past it. The factorization
  is pivoted LU without a Cholesky assumption and fails closed on singular or
  non-finite coupling records, including at snapshot restore; the DC-gain
  autosizers propagate numerical failures as the typed
  `ThermalSolverError::AutosizeFailed` error.
  `ThermalSnapshot.last_coupling` is retyped to the coupling records with an
  optional `last_diag_coupling` beside it, and the snapshot (schema `9`)
  carries the prepare non-HVAC port input vector, the late-arrival delta, the
  per-zone non-port environmental zone-column injection, and the explicit
  three-phase input state (unprepared, prepared, or integrated), so
  post-integrate, standalone-integrate, and restored solves do not count late
  gains twice: `CHECKPOINT_VERSION` advances from `36` to `40` and
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` from `5` to `9`, with no per-equipment
  checkpoint or Python API changes. Checkpoints written by v36 and older
  builds are rejected at load with a version-mismatch error and no migration
  path. All twelve golden manifests are re-captured cleanly from the combined
  tree with `git_dirty=false`: every product digest moves, the eleven
  dwelling and fleet manifests move aggregate metrics, and
  `resstock_2025_fleet` moves its aggregate and homes products without
  per-home metric rows. The numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes", the physics
  rationale in [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md), and
  the divergence record in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-067.

- Fixed: partial-fraction Room AC cooling, cooling ideal-capacity
  net-sensible delivery, and residual ideal cooling condensation. A virtual
  cooling residual now condenses against its 10 C supply air with exact
  moisture conservation, and all six DX cooling classes plus `IdealHvac`
  invert signed post-DSE served-zone net sensible `IdealCapacity` demand
  piecewise across single-speed, variable-speed, and discrete multi-stage
  ideal modes with the cubic blower affinity law and the post-economizer
  compressor runtime fraction preserved; variable-speed ideal solves the
  exact bracket root of `N(f) = request` with `T = b(f)` rather than
  interpolating endpoint capacities. Room AC no longer adds a phantom
  separate blower draw by default: the typed config's optional SI
  `fan_power_w_per_m3_s` defaults to zero because EER/CEER nameplate ratings
  already include the fans, and an explicit validated override remains
  available without Python API or stub changes. `CHECKPOINT_VERSION` stays
  `36`, `AC_CHECKPOINT_VERSION` stays `7`, and
  `IDEAL_HVAC_CHECKPOINT_VERSION` advances from `2` to `3` because restored
  cooling requests switched from gross coil capacity to target-filtered
  net-sensible served-zone demand and checkpoints now carry the source step's
  delivered capacity, fan heat, operating mode, and runtime ideal-capacity
  mode so restore reproduces both ideal and curve-corrected non-ideal steps;
  `DefaultsDigest` is unchanged. `IdealHvac` checkpoints preserve the signed
  band-resolved request across an immediate restore and re-save, delivery is
  suppressed when control clears the comfort target, and `IdealHvac`
  `THERMAL_OUTPUT_W`
  is fan-inclusive (`coil_w + fan_heat_w`). All 13 Rust OCHRE parity fixtures and the Python
  48 h trace are unchanged, eight cooling-active `frame_golden` manifests
  are recaptured, and the four zero-cooling manifests stay bitwise
  identical in the default `compare-all` run (`-F dst` selects only
  `full_year_900s_dst`). The numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes" and the physics
  rationale in [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Fixed: HPXML standalone `PermanentSpa` resolution accepts direct
  `Pumps/Pump` and `Heater` annual loads instead of requiring
  `AttachedToPool`, and fails closed on a spa that declares both
  `AttachedToPool` and direct loads, rejects any declared pump or heater
  whose annual load cannot be resolved rather than letting a usable sibling
  mask it, and reports direct-load failures without blaming the absent
  `AttachedToPool`. A spa with no resolvable direct or referenced load still
  fails closed instead of silently dropping its equipment.

- Fixed: air-source heat pump defrost physics and the HPXML timed
  reverse-cycle defrost policy. `Timed` and `OnDemand` now share one
  reverse-cycle EIR evaluator: a missing `defrost_eir_coeffs` uses the
  OpenStudio-HPXML `0.1528` `Defrosteir` scalar instead of `1.0`, supplied
  coefficients use the standard `Curve:Biquadratic` ordering with `15.555 C`
  floors and the standard `c4*db^2 + c5*wb*db` terms, and the inlet wet-bulb
  solve runs only for wet-bulb-dependent curves. The `OnDemand` continuous
  power multiplier follows EnergyPlus's pre-defrost `0.954 * (1 - tf)` basis,
  and a single mode-independent `defrost_power_multiplier` de-averages the
  discrete Accumulating phase for both ideal and non-ideal commit and preview
  paths (`0.954` for `OnDemand`, unclamped `power_multiplier / (1 - tf)` for
  `Timed`, `1.0` for `Disabled`), so high-duty timed fractions exceed unity in
  the accumulating phase and fine-step discrete compressor electricity and
  defrost draw converge to the coarse-step continuous model (discrete `Timed`
  accumulating capacity keeps the physical
  `(capacity_multiplier / (1 - tf)).clamp(0.0, 1.0)` ceiling, which never
  engages for `tf <= 0.091` including `0.058333` and bounds discrete average
  capacity at `1 - tf` in dry winter air at elevated `tf`).
  `DefrostConfig::validate` rejects negative or non-finite `defrost_power_w`.
  `DEFAULT_DEFROST_TIME_FRACTION` moves to `0.058333`
  (EnergyPlus/OpenStudio IDD); ResStock 2025.1 single-speed IDFs carrying
  OpenStudio `v3.9.0`'s `0.166667` provenance can override the fraction
  explicitly. HPXML `<DefrostModelType>` parses fail-closed and resolves
  absent or `standard` `air-to-air` and `mini-split` heat pumps to
  `Timed + ReverseCycle + 0.058333` with no curve (`0.1528`), fails closed on
  `advanced` for air-source heat pumps (`air-to-air` and `mini-split`), leaves
  ground- and water-source heat pumps at `DefrostConfig::default()` (`OnDemand`,
  for which runtime construction supplies `Disabled` while preserving explicit
  non-`OnDemand` overrides such as `Timed`), and keeps typed
  `DefrostConfig::default()` at `OnDemand`. `defrost_eir_coeffs` and
  `defrost_discrete_cycle` round-trip fail-closed through equipment parameter
  resolution, and the policy survives autosizing. Four golden manifests
  re-captured with `git_dirty=false`, the cz4a per-step diagnostics snapshot
  is re-captured, and the 24 h and 48 h OCHRE HARES heating records moved; the
  numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes", the physics
  rationale in [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md), and the
  divergence record in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-053.
  `CHECKPOINT_VERSION` stays `36`, `HEATER_CHECKPOINT_VERSION` stays `8`,
  `AC_CHECKPOINT_VERSION` stays `7`, and no telemetry key is added.

- Changed: RL action spaces, `ActionPlan`, and both Gymnasium constructors
  share one strict action schema and one canonical field-bounds table.
  Every one of the fifteen signal kinds requires its required fields, rejects
  unknown fields uniformly, rejects two aliases resolving to the same
  canonical slot, and refuses custom bounds outside the typed signal's domain.
  A `reactive_power_var`-only layout infers `ReactiveSetpoint` instead of
  synthesizing a zero `PowerSetpoint`, while `active_power_w` combined with
  `var` is rejected. Advertised cooling setpoints move from `[-50, 80]` to
  `[0, 60]`, and `max_power_w`, `ramp_rate_w_per_s` and `period_s` become
  `[0.0, 1.0e6]`; `active_power_w` and `reactive_power_var` are explicit at
  `[-1.0e6, 1.0e6]`. `DwellingGymEnv.__init__` compiles an `ActionPlan` like
  `VecDwellingGymEnv`, and `hares._hares` adds `infer_signal_type`,
  `validate_discrete_action` and `build_control_signal` while both
  environments delegate bounds, schema inference, discrete validation and
  signal building to the engine. Cross-column ordering validation in
  `Dwelling.check_control` stays authoritative after per-column clipping and
  refuses invalid tuples atomically before stepping, clamp counting, replay
  recording or equipment mutation on every dispatch path.

- Changed: electrical-service mutations and checkpoint or fleet restores
  validate the candidate atomically against every installed unit before
  committing. A resistance water heater retains its configured branch circuit
  and refuses an incompatible phase or voltage with `HaresEquipmentError`;
  a branch-relevant change surfaces its adequacy warnings through
  `take_warnings()`, while an ampacity-only `upgrade_panel` emits no duplicate
  adequacy warnings. `CustomEquipment` gains the optional read-only
  `validate_electrical_service(service)` hook receiving the uniform seven-key
  `ResolvedElectricalServiceDict`; an exception propagates with its original
  type, arguments and traceback while the dwelling, equipment, warning log
  and replay state roll back atomically, and an unoverridden hook is skipped.
  Restoring a full checkpoint or fleet snapshot validates the checkpoint's
  service against the restored equipment state and discards restore-validation
  warnings so the resumed run's warning log matches the checkpoint's saved
  log. No checkpoint or envelope version changes.

- Changed: the twenty-one standard `EndUse` identifiers, canonical order,
  indices and display names are generated from one canonical table, so the
  per-end-use observation channels and rollups (`end_use_electric_w[...]` and
  `end_use_fuel_w[...]`) cannot drift; every published name, order and index
  is unchanged.

- Changed: envelope boundaries that resolve a declared HPXML
  `AssemblyEffectiveRValue` now strip the OpenStudio-HPXML v1.9 combined
  standard `AirFilm` resistance for the boundary's actual type, tilt,
  `FloorOrCeiling`, and exterior adjacency before selecting or scaling LUT
  layers and before the single-resistance fallback, instead of the legacy
  two-constant 0.1585 / 0.2642 m²·K/W film convention or the runtime
  convection-only films. `NominalRValue` layer sums remain material-only
  during LUT row selection. A declared value at or below the standard film
  sum now fails closed naming the boundary, declared value, and film sum
  instead of clamping. Usable explicit material layers, fenestration, ISO
  13370 slabs, and typed foundation walls are unchanged. `CHECKPOINT_VERSION`
  stays at `36`, and BESTEST remains bitwise identical.

- Added: the `pv_watts` PV inverter model on the typed Rust configuration and
  `PV(...)` in Python. `inverter_model: {"model": "pv_watts", ...}` accepts
  optional `nominal_efficiency` (default 0.96, valid `(0, 0.995]`) and
  `dc_ac_ratio` (default 1.10, valid `[0.25, 2.5]`); omitting
  `inverter_capacity_w` derives the AC rating as total DC capacity divided by
  `dc_ac_ratio`. The model is lowered at initialization into the existing
  Sandia curve, so runtime evaluation and `dc_from_ac` add no curve variant or
  branch. On the active electrical path and whenever an explicit inverter
  rating is configured, the effective active-power rating is the single basis
  for the part-load curve, stored `inverter_capacity_w`, omitted
  `inverter_capacity_va`, and IEEE 1547 Volt-Watt and frequency-Watt droop
  targets. The inactive legacy scalar path with no explicit rating retains
  its nameplate-times-efficiency droop base, preserving direct API behavior.

- Changed: HPXML PV systems resolve to OpenStudio-HPXML / EnergyPlus PVWatts
  defaults. `<Location>roof</Location>` or an omitted location resolves to
  `RoofMounted` (NOCT 49 C) and `ground` or `other` to `OpenRack` (NOCT 45 C);
  every HPXML array enables De Soto `Physical` incidence-angle attenuation
  (`n = 1.526` for Standard, ThinFilm, or omitted, `n = 1.3` for Premium) and
  a resolved efficiency at or below 0.995 emits the `pv_watts` inverter with
  1.10 DC:AC. Explicit `<InverterEfficiency>` values in `(0.995, 1.0]` fall
  back to the flat scalar efficiency with a structured warning, and invalid
  values fail resolution. Direct Rust `PvConfig`, `DcPvConfig`, and Python
  `PV(...)` defaults are unchanged, and no checkpoint format version changes.

- Changed: ceiling fan energy scales with climate cooling months. HPXML
  resolution now honors `<LabelEnergyUse>` ahead of `<Airflow><Efficiency>`
  (default 42.6 W), defaults an omitted `<Count>` to raw bedrooms plus one,
  emits zero energy when the home has no residents, and omits an absent
  `month_multipliers` array. Dwelling assembly derives the strict above 63 F
  monthly mask from full-year weather and applies the unweighted
  `sum(months) / 12.0` duty factor once across the CSV column, HPXML profile,
  and default profile schedule tiers; a climate-dependent fan without
  full-year monthly weather averages fails assembly, and an explicit
  `max_electric_power_w` remains authoritative.

- Fixed: air-source heat pump crankcase heater ownership, defaults, and
  thresholds, and the HVAC blower cubic affinity law. Paired and
  heating-only ASHP/MSHP units now own the crankcase heater on
  `HeatPumpHeater` (`EndUse::HVAC_HEATING`) at the EnergyPlus and
  OpenStudio-HPXML thresholds (ASHP 50 W at 10.0 C, MSHP 15 W at 0.0 C)
  with the final post-duty, post-`PowerLimit` compressor runtime fraction,
  resistive `(V / V0)^2` voltage response, zero reactive power, zero indoor
  sensible heat, and no served-zone `space_fraction` scaling; the paired
  cooler stays at 0 W, cooling-only ASHP/MSHP units own the heater on
  `HpCooler`, standalone central AC keeps 50 W / 12.78 C HPXML, room AC
  defaults to 0 W, and GSHP/WSHP disable the heater and reject explicit
  positive watts fail-closed at resolution and initialization. HPXML
  `<HeatPump>` accepts both `<extension><CrankcaseHeaterPowerWatts>` and
  `<CrankcaseHeaterWatts>` with a present direct value taking precedence
  over the extension value; an `is_mini_split` ASHP heater wrapper takes
  the 15 W / 0 C mini-split crankcase defaults and an `is_mini_split` ASHP
  cooler wrapper takes the 0 C threshold. Economizer free cooling reports
  the post-economizer compressor runtime fraction so a fully covered load
  holds the compressor off and energizes the crankcase heater.
  `HeatPumpCommonConfig` adds `compressor_pair_id` for the explicit
  overlap-only heater/cooler
  companion interlock: roster planning orders an overlapping cooler before
  its heater, forwards the delivered cooling compressor runtime fraction
  (zero on failure or rollback) to suppress crankcase draw, fails closed on
  duplicate same-axis identifiers or overlaps between unmatched units and
  unidentified opposite-axis units. Default non-overlapping and single-mode
  configurations accept `None` at zero cost, and an already matched pair is
  exempt from the unidentified-overlap check. `CRANKCASE_KW` telemetry reports SI
  watts and verbosity 8 adds a `Crankcase Power (kW)` heater column.

  Forced-air blowers now follow the cubic affinity law
  `(q / q_design)^2 * fan_power_w_per_m3_s * q` with an exact bitwise
  linear short-circuit at `q == q_design`. Absolute fan power and ER-only
  airflow anchor to the primary-stage maximum, and the autosize rebuild
  preserves caller-supplied typed scalar, nested duct, and metadata fields
  instead of dropping fields outside a preserve list. Every forced-air
  typed config adds an optional SI `design_airflow_m3_s` override validated
  fail-closed
  against the unit's own maximum primary-stage airflow; `Dwelling` resolves
  one shared `Q_design = max(Q_heat_max, Q_cool_max)` per air handler once
  after autosizing and config overrides from explicit HPXML heat-pump
  system identifiers, programmatic `compressor_pair_id` values, or one-to-one
  furnace plus central-AC `DistributionSystem/@idref` pairs, excluding backup
  capacity and economizer outdoor-air flow. ER-only heating uses full primary
  heating design airflow across the step and delivery previews, the economizer
  OA damper penalty keeps its linear incremental form, and the cooling coil's
  entering-air shaft heat uses the cubic law. Nine golden manifests
  re-captured; the numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes", the physics
  rationale in [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md), and
  the OCHRE divergences in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-055 and
  D-056. `CHECKPOINT_VERSION` stays `36`, `PINNED_SCHEMA_SHA256` and every
  per-equipment checkpoint version are unchanged, and `load_state` resets
  the transient crankcase and companion runtime fractions.

- Added: runtime multipliers for loads, DHW draws, occupancy, and operable
  windows. `ControlSignal.usage_multiplier(multiplier)` (and the matching
  `DispatchRequest` / `Signal` shapes) accepts a finite factor `>= 0.0`
  (including above `1.0`), scales scheduled load power, event and wet
  appliance cycles and draws, and all five water heater fixture and appliance
  draws once without moving configured baselines, and releases with `1.0`.
  `Dwelling.occupancy_multiplier` / `set_occupancy_multiplier(multiplier)`
  scales scheduled occupants, occupancy gains, telemetry and the
  `OccupantsPresent` observation; `Dwelling.natural_ventilation_open_fraction_override`
  / `set_natural_ventilation_open_fraction_override(fraction)` layers a
  validated `[0.0, 1.0]` or `None` operable-window override atop the configured
  policy with the comfort, availability, outdoor-cutoff, HVAC-interlock, and
  `max_ach` precedence unchanged. `ActionPlan` compiles the five reserved
  targets `@plug_loads`, `@appliances`, `@water_heaters`, `@occupancy`, and
  `@natural_ventilation` with `ActionPlan.NAT_VENT_RELEASE = -1.0` (release
  before clamping, other negatives rejected), expands equipment groups
  deterministically through the typed usage group (`ProtocolBridge` excluded,
  `IndirectTank` included, empty groups a no-op).
  `Dwelling.usage_group_targets(target)` exposes the sorted live-roster
  membership used by the Python fallback paths. Equipment and dwelling targets
  apply symmetrically through `batch_step`, `batch_step_with_plan`,
  `SteppableFleet.step_into_buffers`, and both Gym environments (including the
  legacy and pure-Python fallbacks). The Gym
  action vocabulary, `ActionPlan` bounds and `_hares.pyi` stubs carry the new
  fields with release-enabled operable-window bounds at full type completeness.
  Checkpoints move from version `35` to `36`, the thermal snapshot schema from
  `4` to `5`, the `HARESFS\0` fleet envelope from `2` to `3`, and the seven
  equipment checkpoint versions by one each; default-multiplier runs keep 0-ULP
  bitwise parity on all twelve golden manifests and the sixty-four OCHRE
  parity checks. See [docs/python.md](docs/python.md) and
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Added: the reactive-mode release signal.
  `ControlSignal.reactive_mode_release()`, `Signal.reactive_mode_release()`
  and `DispatchRequest.reactive_mode_release(target, priority=...)` name
  the release form of the external reactive-power overrides
  (`ReactiveSetpoint`, `PowerSetpoint(reactive_power_var=...)` or
  `PowerFactorSetpoint`): it carries no value and requires
  `REACTIVE_SETPOINT` (the capability shared with `ReactiveSetpoint`;
  `PowerSetpoint(reactive_power_var=...)` requires `POWER_SETPOINT`, and
  `PowerFactorSetpoint` requires `POWER_FACTOR_SETPOINT`). Equipment whose
  reactive-control handler does not implement the release refuses the
  signal at dispatch, which the dwelling records as a warning like any other
  unsupported signal. On the RL action path a `ReactiveSetpoint` layout
  gains the optional discrete `release` column: `0` commands the row's
  `var`, `1` releases, and the value is validated as an exact integer and
  never clipped.

- Added: IEEE 1547-2018 autonomous Volt-VAR and Volt-Watt on the PV inverter.
  A `der_1547` block carrying `volt_var` runs the Category B (Table 8)
  reactive droop, absorbing vars on an over-voltage and injecting them on an
  under-voltage through an open-loop response time, and `q_at_night` decides
  whether a dark array still acts as a STATCOM. A `volt_watt` block runs the
  Table 10 active-power ceiling, composed with the frequency-Watt response and
  backing the array's DC operating point out with it, and it stays in force
  while an external reactive command drives the inverter. The two internal
  channels `der1547_vv_q_pu` and `der1547_vw_limit_pu` report the response,
  and `q_source` reports `4.0` (`volt_var`) while the autonomous response
  governs. Configured Volt-VAR/Volt-Watt inverters are limited by the
  continuous apparent-power circle instead of a minimum power factor, so a
  Var-priority inverter may deliver the standard's Table 7 example
  (`PF = 0.414` at `P = 0.20`, `Q = 0.44` of the rating).

- Added: the PV `inverter_capacity_va` apparent-power rating. `PV(...)` and
  the typed PV config accept it; an omitted value resolves to the effective
  active-power rating, and a supplied value below it is rejected at the
  config boundary. A VA-oversized (for example 1.11x) IEEE 1547-2018
  Category B inverter is modelled without changing the DC/AC ratio bounds or
  the Sandia inverter resolution, both of which are active-power quantities.

- Added: PV acts on the reactive-mode release, returning its reactive output
  to the autonomous response (the Volt-VAR curve when configured, else the
  config's displacement power factor). The transfer is bumpless: the voltage
  response ramps from the reactive power the inverter last delivered through
  the profile's open-loop response time. PV's inverter priority now follows
  the profile: `Var` when a Volt-VAR curve is configured, `Watt` otherwise,
  with an explicit `Der1547Settings.priority` or a runtime
  `InverterPriorityMode` signal winning over that default.

- Changed: the PV checkpoint format is version 8. It persists the live
  apparent-power rating, the inverter-priority pin, the reactive authority,
  the last step's published reactive source, and the whole grid-code
  controller snapshot (profile, trip state and voltage-response filters), so
  restoring over already-stepped equipment replaces the destination's previous
  outcome as well as the configuration it was built with, and zeroes the
  restore-instant AC/DC/reactive delivery and loss accounts.
  Rust `Dwelling::load_checkpoint` and Python `Dwelling.restore_state` refuse
  a PV checkpoint written by an earlier build with their version error, so a
  run moves forward by saving with this build.

- Changed: `HARESFS` fleet snapshots are envelope version 2, because the
  runtime sidecar's dispatch queue carries the reactive-mode release
  signal. `SteppableFleet.restore_state` refuses a frame written by an
  earlier build with its envelope-version error, so a running fleet moves
  forward by snapshotting with this build. The dwelling checkpoint
  container keeps its existing `CHECKPOINT_VERSION` (35), while PV (v8),
  Battery (v7), and EV (v12) equipment checkpoint blobs bumped and refuse
  earlier versions, so dwelling checkpoints containing those DERs must be
  re-saved with this build.

- Added: IEEE 1547-2018 autonomous Volt-VAR and Volt-Watt on the battery and
  DC-coupled hybrid inverter, with signed storage Volt-Watt composition,
  pre-commit apparent-power-circle limiting across `Watt`, `Var` and `Cpf`
  priority, `INVERTER_PRIORITY_MODE`, `ReactiveModeRelease` bumpless control,
  and the tripped-inverter zero-reactive-output safety fix that preserves
  live-bus 10 W auxiliary standby. The assembled battery's
  `inverter_capacity_va` is the live apparent-power rating;
  `Dwelling.update_der` changes it and the grid-code profile atomically, and
  `resolved_model()` reads it back. Battery and hybrid checkpoints are version 7.
  An AC-coupled battery's `inverter_capacity_va` must now be at least its
  active-power rating, matching the existing hybrid rule. Battery checkpoints
  also persist the published reactive source and whether the inverter was
  reactive-online on the last step, so between-step authority changes and
  reconnections refresh an online source while a genuine offline zero stays
  zero, and disconnecting normalizes the previous active mode to `Standby`.
  Restore rebuilds the grid-code telemetry from the checkpoint and zeroes the
  destination's previous restore-instant active and reactive flows.

- Added: IEEE 1547-2018 autonomous Volt-VAR and Volt-Watt on the EV inverter
  with the three-way export capability split: V2G runs both responses,
  V2L-only supports Volt-VAR while utility-connected and rejects Volt-Watt,
  and a unidirectional EV rejects `der_1547`. The EV gains
  `INVERTER_PRIORITY_MODE`, `ReactiveModeRelease`, the tripped zero-VAR
  safety gate preserving island V2L, live `charger_capacity_va` / grid-code
  mutation through `Dwelling.update_der` (using the unified
  `inverter_capacity_va` keyword), and checkpoint version 12, which
  persists the reactive-online state alongside the published reactive source.
  Frequency-Watt uses only enabled export legs' ratings, and removing the
  grid-code layer may restore the legacy active-power-priority rating regime.
  Off-home checkpoints serialize zero residential output and `Off` mode
  without rewriting the live last-step outcome; heater draw is kept only for
  a supplied away session, so no unsupplied heater load is restored.

- Added: `Dwelling.update_der(name, inverter_capacity_va=..., der_1547=...)`
  on the Python API, with strict overloads for the rating-only, profile-only
  and combined forms. It validates exact keyword presence and returns whether
  the equipment changed; empty updates, unknown keywords, bool or non-finite
  ratings, removing the layer while tripped, non-DER equipment and
  `CustomEquipment` fail closed without mutating live state, while a valid
  update preserves SOC, stored energy, thermal state, degradation and the
  clock.

- Changed: `Dwelling.resolved_model()` and `DwellingBlueprint.validate()` now
  return the same resolved-model read-back, including each equipment entry's
  live `inverter_capacity_va` (live apparent-power rating for PV, Battery, and
  EV, including unidirectional EVs; `None` for all other equipment) and
  `der_1547` (`None` when no layer is configured) fields and the unified site sources, windows,
  infiltration, natural-ventilation, setpoint and boundary provenance blocks.
  `resolved_model()`'s boundary `kind` labels now use the `BoundaryType`
  PascalCase names (`Wall`, `FoundationWall`, ...) matching `validate()`, and
  the strict `VoltVarCurveDict`, `VoltWattCurveDict`, `ResolvedDer1547Dict`,
  `ResolvedParameterDict` and `ResolvedEquipmentDict` TypedDicts are exported
  from `hares`.

- Fixed: multi-stage DX ideal-mode staging and full-load top-stage rated
  reporting. Discrete multi-stage cooling and heating modes now bracket
  the ideal request across the curve-corrected capacity ladder instead of
  locking cooling and time-staged heating at Stage 0, blending adjacent
  stage capacity, compressor power, SHR, and fan power extensively with
  unity PLR, PLF, and RTF from the Stage-0 ceiling upward; heating
  brackets against the post-defrost ladder, nets a continuous resistive
  defrost element before sizing the coil, and, when the compressor is
  available, engages electric-resistance backup when the gross request
  exceeds available heat at the selected operating point (including
  delivering fan heat for discrete multi-stage ideal heating). Startup
  degradation, external curtailment, or compressor unavailability can
  require backup below the nameplate top-stage ceiling. Non-mini-split
  heat-pump heaters now honor an explicit `speed_control_mode` with its
  matching no-curve PLF degradation coefficient `Cd` (preserving explicit
  `plf_cd` overrides), and `resolved_model()["equipment"]` reports the
  full-load top stage for `rated_capacity_w` and `rated_eir`. For a
  heat-pump cooler with no scalar cooling EIR and no explicit PLF curve,
  the top-stage fallback also supplies the SEER-derived PLF cycling
  coefficient used by `MultiSpeedInterpolated` fine-cycling and
  below-Stage-0 ideal-discrete cycling. `HEATER_CHECKPOINT_VERSION` bumps
  from `7` to `8` to persist `plf_state` on `HeaterState` (matching
  `AirConditionerState` for exact restore-instant PLF parity across ideal
  and non-ideal runs), while global `CHECKPOINT_VERSION` stays `35`,
  `AC_CHECKPOINT_VERSION` stays `7`, and no golden manifests re-capture;
  the ideal-mode discrete divergence from OCHRE is documented as D-054 in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md), and the
  physics rationale in
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Added: electrical service panel ampacity, instantaneous panel headroom
  channels, and live mid-run panel upgrades. HPXML
  `<ElectricPanels><ElectricPanel>` `<MaxCurrentRating>` (decimal strings
  accepted) and `<Voltage>` (120 or 240) resolve onto the dwelling's live
  service behind wholesale explicit-config precedence, with
  `busbar_rating_a` left unset for an HPXML panel.
  `Dwelling.resolved_model()` and
  `DwellingBlueprint.validate()` return the uniform seven-key
  `ResolvedElectricalServiceDict` for `electrical_service`.
  `Telemetry.panel_headroom_w` [W] and `Telemetry.panel_headroom_va` [VA]
  report the instantaneous margin below 100% of the declared main breaker
  (NEC 2023 and UL 489 apply the 80% factor only to sustained three-hour
  loads), with `NaN` before the first step or without a declared breaker
  and exactly `0.0` during a raw utility outage; the same channels are
  resolved on `ObservationPlan` as `panel_headroom_w` and
  `panel_headroom_va`. `Dwelling.upgrade_panel(main_breaker_a, *,
  busbar_rating_a=None)` and `Dwelling.set_electrical_service(service)`
  validate the whole candidate before mutating, reject Python `bool`
  ampacities (`TypeError` from `upgrade_panel`, `ValueError` from
  `set_electrical_service` table validation), preserve an existing busbar
  when `busbar_rating_a` is omitted, skip the replay blocker on no-op calls,
  and update installed equipment, dynamically added or replaced equipment
  and `estimate_pv_capacity` without a service override. Checkpoints and
  `SteppableFleet` snapshots persist the live service:
  `CHECKPOINT_VERSION` moves from `34` to `35`.

- Added: `SteppableFleet` batch construction and zero-copy buffer stepping.
  `SteppableFleet.from_hpxml_batch(hpxml_paths, weather_paths, *,
  start_time=None, duration=None, dt_seconds=None, config=None,
  enable_zip_voltage=True, n_threads=0, schedule_paths=None, defaults=None,
  bldg_ids=None, overrides=None)` builds one fleet from HPXML documents
  (scalar or per-home weather, optional schedules, defaults, building ids
  and overrides), using parsed handles as parsed. `enable_zip_voltage=True`
  keeps the voltage-dependent ZIP table and `False` forces constant active
  and reactive power across every class the defaults tree resolves,
  including custom rows. `SteppableFleet.observation_plan(fields)` returns a
  `FleetObservationPlan` (`n_dwellings`, `n_fields`, `fields`,
  `field_units`) resolved over the whole roster, with `0.0` for absent
  power, flow and end-use channels and `NaN` for absent state channels,
  and a per-fleet identity that keeps plans valid across snapshot and
  restore. `SteppableFleet.set_grid_voltages(voltages_pu)` applies a
  validated per-home voltage vector, and `SteppableFleet.step_into_buffers(
  outputs, *, actions=None, action_plan=None, voltages_pu=None)` fills one
  or more `(FleetObservationPlan, buffer)` float64 output pairs from one
  step, validates all input and output buffers (shape, dtype, alignment,
  contiguity, and pairwise non-overlap) before mutating anything, releases
  the GIL, returns `[]` on healthy steps, and reports failed homes or
  observations as `FleetStepError` dicts (`dwelling_index`, `bldg_id`,
  `error`, `skipped`, `observation_index`) with their rows set to `NaN`.
  `FleetObservationPlan` and `FleetStepError` are exported from `hares`;
  callers must not access a supplied buffer or alias from another Python
  thread until the call returns. `DwellingConfig` raises `ValueError` when
  handed a generated `ParsedSchedule` handle because record-based configs
  require a file- or text-backed schedule source.

- Fixed: air-source heat pump ideal-mode defrost and HPXML
  `<HeatingCapacityRetention>`. The ideal-mode compressor now bounds its
  delivered heat by the post-defrost available capacity before it clamps
  the solver's request and before it sizes electric-resistance backup, so
  frost loss both derates the compressor and calls for backup when the
  remaining capacity no longer covers the pre-duct-loss demand; the frost
  loss no longer creates a saturation step in the ideal part-load ratio,
  and the on-demand defrost electric draw follows EnergyPlus's
  `0.1528 * (rated / 1.01667) * time_fraction * runtime_fraction` with
  the `0.954 * (1 - time_fraction)` input-power multiplier. HPXML
  `<HeatingCapacityRetention>` (the canonical
  `<extension><HeatingCapacityRetention><Fraction>`/`<Temperature>` pair,
  plus the direct-child alias) now parses into the typed heat-pump
  configuration and re-anchors the heating capacity curve to
  OpenStudio-HPXML's 47 F-preserving line: the curve holds its rated 47 F
  capacity exactly and hits the declared retained fraction at the
  declared outdoor temperature, where the previous uniform coefficient
  scaling drifted the rated capacity and left cold-outdoor quadratic
  bowing. Invalid retention input (a partial pair, a conflict with
  `<HeatingCapacity17F>`, a non-finite or out-of-domain value, or either
  retention form on a ground- or water-source heat pump) fails closed at
  both the HPXML parse and the typed configuration boundary.
  `<HeatingCapacity17F>` now also requires a finite, positive
  `<HeatingCapacity>` so its retained-capacity ratio can be resolved
  (previously it was silently ignored on autosized units without a declared
  rated capacity); to migrate an autosized HPXML document that declares
  `<HeatingCapacity17F>`, either declare a finite positive
  `<HeatingCapacity>` or remove `<HeatingCapacity17F>` (or switch to
  `<HeatingCapacityRetention>`). Four ASHP-bearing golden manifests
  re-capture (the movements are recorded in the numeric log under
  [docs/python.md](docs/python.md)); the other eight, including
  `resstock_2025_fleet`, stay bitwise identical. No checkpoint version
  changes.

- Added: conditioned and unconditioned zone metadata on every dwelling
  read-back. `Dwelling.resolved_model()` and `DwellingBlueprint.validate()`
  carry a `zones` list (each zone's id, canonical name, zone-type label,
  conditioned flag, assembled volume and resolved floor area, sorted by
  ascending zone id), `Dwelling.latest_env()["zones"]` carries
  `zone_type` and `is_conditioned` per zone, and `Telemetry.zone()` returns
  the aligned ids, types and flags beside the zone temperatures. A
  conditioned attic, garage or foundation merges into the conditioned zone
  at parse, so only the `Conditioned` zone type reports
  `is_conditioned == True`.

- Added: expanded SI observation channels on `ObservationPlan`:
  `gas_power_w`, the volume-weighted `conditioned_living_air_temp_c`,
  `mass_node_temp[<node_id>]`, `aux_strip_frac`, `ev_connected[Name]`,
  `ev_connected_soc[Name]`, `end_use_electric_w[<end_use>]`,
  `end_use_fuel_w[<end_use>]` and `heat_flow[<path>]`. Each field's SI unit
  is readable from the new `ObservationPlan.field_units`, every channel
  reads zero-copy into a caller-owned buffer, and each new channel is
  bitwise identical between the live observation and the telemetry
  snapshot's row. `Telemetry.gas_power_w` reports the last completed
  step's fuel power. The step- and port-derived channels report NaN before
  the first step and after any checkpoint or fleet-snapshot restore, until
  the next completed step. State-backed channels stay valid after a restore
  to an initialized step; the step-0 observation row is all NaN.

- Added: battery `PowerSetpoint` SOC bounds. `min_soc` and `max_soc`
  optionally narrow the operating window against the pack's hardware
  limits, on the direct `ControlSignal` and on the `ActionPlan` column
  alike. The window is validated in full before anything mutates (an
  inverted or collapsed window is rejected atomically, leaving the
  dwelling untouched), and the ceiling clamp is symmetric with the floor:
  a pack that enters a step above the ceiling is not dragged down to it,
  it just cannot charge further.

- Added: the precompiled `ActionPlan` vocabulary expands to
  `PowerSetpoint` (with the `min_soc`/`max_soc` columns),
  `ReactiveSetpoint`, `ModeOverride` and `DemandResponse`. Discrete
  columns (`mode`, `level`, `duration_s_present`) are validated as exact
  integers inside their declared bounds and are never clamped: an invalid
  value is refused before any dwelling changes. Read-only action buffers
  are accepted without copying, and an action buffer that shares bytes
  with the observation buffer is rejected.

- Fixed: `Mode` and `DRLevel` expose their canonical integer codes.
  `Mode.Defrost.code == 3` and `Mode.Standby.code == 4` (the pair was
  inverted), with `Mode.from_code`/`__int__` and the matching `DRLevel`
  accessors (`0` through `4`) agreeing with `ActionPlan` dispatch.

  This fix made no checkpoint schema change of its own, and every golden
  manifest stays bitwise identical in the default and DST comparisons.

- Fixed: thermostat setpoint handling for close and inverted heating/
  cooling pairs. The minimum cooling-minus-heating separation is now the
  analytical `min_setpoint_gap_c()` (zero for a `deadband_offset` at or
  below `0.5`, `(2 * offset - 1) * hysteresis` above) instead of a hardcoded
  `2 * hysteresis` that silently lowered heating setpoints on valid homes
  and counted false cross-tier deadband events on them, and an HPXML hour
  whose cooling setpoint sits below its heating setpoint reconciles both
  axes to the exact midpoint (OpenStudio-HPXML's rule) instead of widening
  the pair to a symmetric `2 C` band. Construction-time cross-tier setpoint
  checks no longer emit false warnings for resolver-seeded constants that
  are shadowed by an active schedule source, and the `IdealThermostat` actor
  and its registry configuration also accept `deadband_offset` while
  validating `deadband_c`, `hysteresis_c`, and `deadband_offset` at actor
  creation, so actor validation uses the same analytical gap as equipment
  initialization. Three golden manifests are re-captured and the other nine
  stay bitwise identical, and the OCHRE parity corpus keeps its other twelve
  fixtures bitwise identical with the inverted fixture's energy and peak
  divergence from OCHRE's fixed `1 C` gap locked two-sided; the measured
  deltas are in [docs/python.md](docs/python.md) under "Numeric changes".

- Fixed: ducted ideal-mode HVAC now sizes from the pre-DSE demand. The
  ideal-capacity solve returns the served zone's post-DSE sensible
  demand, while each unit's routing multiplies its delivered air by the
  duct distribution system efficiency, so ducted furnaces, heat pumps
  and air conditioners running on ideal dispatch delivered only the
  duct efficiency's share of the solved load: zones drooped below their
  heating setpoint, variable-speed stages selected one bracket low, and
  electric resistance backup starved when the heat pump alone could
  serve the zone load but not the gross demand its ducts waste. Every
  ideal-mode consumer now inverts the request through the canonical
  `pre_dse_capacity_w` (exact identity at `dse >= 1.0`, overflow-capped
  division below 1.0, `0.0` fail-closed when `dse <= 0.0`, `dse` is
  non-finite, or `zone_load_w` is non-finite), while the dispatched
  `IdealCapacity` signal stays strictly post-DSE across the thermal
  solver, the feedback actor, and the sequential HVAC allocation. The
  `(1 - dse)` remainder lands in the duct zone. With available capacity,
  fan-free heating closes the solved sensible demand, and heat-pump
  backup residuals subtract blower heat; other fan-powered heating
  retains that heat. Cooling sizes total sensible plus latent capacity
  before economizer credit; after routing, the coil and economizer
  together close that total before fan heat, while the served sensible
  net follows the coil's `SHR` and fan heat. Ten ducted coarse timestep
  golden manifests re-capture (the movements are recorded in the numeric
  log under [docs/python.md](docs/python.md)); unmet load hours drop
  across all three year-scale fixtures (`full_year_hourly` 983.0 to
  333.0 h, `full_year_900s_dst` 166.75 to 78.25 h, `consumer_shape_900s`
  91.25 to 88.0 h), clear to 0.0 h on the three short winter fixtures
  (`month_boundary_billing_3600s` 35.0 to 0.0 h,
  `leap_year_february_900s` 2.25 to 0.0 h, `weather_wrap_900s` 2.25 to
  0.0 h), drop 6.25 to 6.0 h on `der_pv_battery_ev_900s`, and hold on
  the other three moved manifests; the untouched `fleet_same_offset_300s`
  and `resstock_2025_fleet` manifests stay bitwise identical. No
  checkpoint version changes.

- Fixed: inter-zone exterior-face longwave radiation and enclosed-zone
  ScriptF wiring. A non-same-zone inter-zone boundary (a foundation
  ceiling, an attic floor, a garage ceiling, or a garage wall facing
  another enclosed zone) now radiates from its exterior face to the
  adjacent zone's star node instead of carrying a convection-only exterior
  film with no longwave term. The crawlspace floor's reduced A-matrix
  resistance drops from `1.888` to `0.997 m^2*K/W`, the garage walls lose
  their excess insulation, and the roof-to-attic-floor longwave path
  (including a radiant barrier's effect) is restored; the exterior
  emissivity follows the resolved face (`0.90` opaque, `0.84`
  fenestration, `0.05` radiant-barrier attic). The outer surface node and
  the adjacent star node are capacitance-free floating nodes, so no RC
  state variable is added. The experimental `ScriptF` interior-LWR path is
  completed alongside: the enclosed-zone predicate now includes `Garage`,
  so its material nodes and inter-zone exterior faces are wired and its
  radiant and solar gain distributes area-weighted to its surfaces there,
  and the conditioned-interior diagnostics guard explicitly. Production
  `StarMesh` keeps its conditioned-only surface wiring, so an unconditioned
  zone's internal gain still lands on the zone air input (its surfaces
  share the zone sensible input), exactly as for the attic and the
  foundation. Nine of the eleven default `frame_golden` manifests re-capture:
  `consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`, and
  `weather_wrap_900s`. The DST `full_year_900s_dst` also re-captures;
  `fleet_same_offset_300s` and `resstock_2025_fleet` stay bitwise identical.
  `CHECKPOINT_VERSION` moves from `33` to `34` (the production StarMesh change
  adds no state variable,
  while the experimental `ScriptF` snapshot shapes move), so a v33
  checkpoint is refused. See [docs/python.md](docs/python.md) under
  "Numeric changes", [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md),
  and [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-051.

- Fixed: `CoreOutput.latent_cooling_w` now reports a running dehumidifier's
  latent removal and a restored cooling `IdealHvac`'s sensible/latent split
  instead of `None`. A dehumidifier step publishes `-latent_removal_w`
  (canonical `0.0` while inactive), its restore publishes the zero-flow
  `0.0`, and a restored ideal HVAC cooling checkpoint republishes the same
  sensible and latent split its step would. No checkpoint version, output
  column, or golden digest moves.

- Changed: PV roof attachment and mount location. A PV array now attaches
  to the roof with the largest remaining area among the roofs tied on the
  smallest summed orientation difference, instead of the first roof in
  boundary order, so a flat array on a building with a small flat garage
  roof declared before a larger main roof shades the main roof and no
  longer trips the roof-coverage error. A flat roof or flat array (tilt at
  or below `1e-6` degrees) matches independently of azimuth, explicit
  attachments reserve their collector area before automatic placement,
  automatic attachment runs largest capacity first, and unattached-array
  warnings emit in declaration order. New: PV mount location. The HPXML
  `PVSystem/Location` element and a typed `mount_location` field on the PV
  configs (`roof` by default, `ground` or `other`) detach an array from the
  roofs entirely, a non-roof mount assembles with zero warnings even when
  its collector area exceeds every roof's, an unresolvable location such as
  `wall` fails HPXML parsing, and a non-roof mount carrying a roof
  attachment fails configuration closed across the typed configs, every
  override channel and the hybrid PV-battery form. Two golden manifests
  re-capture and the other ten, together with the OCHRE parity corpus, stay
  bitwise identical; the measured deltas are in
  [docs/python.md](docs/python.md) under "Numeric changes".

- Changed: a declared HPXML heating or cooling load fraction no longer
  scales an HVAC unit's runtime delivered output or metered input. A zone
  and axis served by several systems, or by one partial system, is served
  by a roster-frozen sequential allocation: the systems are ordered by
  their OpenStudio-HPXML source rank (`hvac.rb:5482`), each is asked for
  its share of the remaining sensible load, and the unserved `1 - F`
  share is covered by the availability-gated `ResidualIdealHvac` category
  (also exposed as `hares.ThermalCategory.ResidualIdealHvac`, sensible
  only; a blackout, island, unavailable period, or forced-off override
  suppresses it with the real delivery). A single full-fraction
  system keeps its previous behavior bit for bit. Fraction-aware
  autosizing now scales the raw design heating, cooling, and backup loads
  by the axis fraction before Manual S oversizing and
  `<AutosizingLimits>`, so a partial system is sized once to
  `f * Q_design` and delivers up to its whole nameplate with no `f^2`
  starvation. The per-equipment checkpoint versions are `7` for the air
  conditioner and heat-pump heater, `4` for the furnace, `5` for the
  boiler, `3` for the baseboard, and `2` for ideal HVAC; each refuses
  older blobs and the global `CHECKPOINT_VERSION` is unchanged.
  `fleet_same_offset_300s` is re-captured; the movements are recorded in
  the numeric log under [docs/python.md](docs/python.md).

- Fixed: HPXML conditioned attic and conditioned garage locations now resolve
  as conditioned space across zone parsing and the downstream consumers below.
  `attic - conditioned` and `garage - conditioned` classify as the conditioned
  zone instead of a separate attic or garage zone, a conditioned attic with no
  `<Vented>` and a garage with `<GarageType><Conditioned>true</Conditioned>`
  merge into the conditioned space instead of building unconditioned zones,
  and a conditioned attic no longer poisons a sibling unvented attic's
  `<Vented>false</Vented>` flag. A heat pump water heater in a
  conditioned attic or garage now takes the convective zone gain
  (`wall_heat_fraction = 0.0`, matching OS-HPXML and conditioned basements or
  crawlspaces rather than OCHRE's living-space partition-wall split), a
  conditioned attic or garage surface counts as
  conditioned space for the infiltration geometry, and a
  `garage - conditioned` appliance location resolves to conditioned space
  (matching the HPXML schema, which does not allow `attic - conditioned` for
  appliances). Lighting in a conditioned garage (whether declared under
  `<Enclosure><Garages>` or expressed via `garage - conditioned` surface
  adjacency) keeps its garage schedule and annual energy, with its heat
  assigned to the conditioned zone when no separate Garage zone exists.
  `CHECKPOINT_VERSION` remains `33`, no golden manifest moves,
  and the OCHRE parity corpus is bitwise unchanged. See
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-050.

- Changed: HRV/ERV economizer bypass is now strictly opt-in. An HPXML
  `VentilationFan` that declares no bypass fields, and any `VentilationConfig`
  that omits them, runs with the recovery core in circuit. The old `18..24 °C`
  outdoor default silently bypassed recovery on every HPXML HRV/ERV, zeroing
  sensible and latent effectiveness and cutting supply-fan power to `0.6` of
  rated even when outdoor air was warmer than the zone or the zone already
  wanted heat. `VentilationConfig` gains `bypass_indoor_min_temp_c` and
  requires all three of `bypass_temp_min_c`, `bypass_temp_max_c` and
  `bypass_indoor_min_temp_c` together: an incomplete triple, a non-finite
  value, an inverted band, or any bypass field on a coreless exhaust or
  balanced fan fails closed at init with a descriptive error. When configured,
  a single thermodynamically gated predicate actuates the bypass only within
  the inclusive outdoor band, strictly below the zone temperature, strictly
  above the indoor comfort floor, and, for an ERV with latent recovery,
  strictly below the zone's moist-air enthalpy. `resolved_parameters()` reports
  `bypass_configured` for HRV and ERV units and, when configured, the three
  thresholds in Celsius; coreless exhaust and balanced fans omit bypass
  parameters. No checkpoint schema change (`CHECKPOINT_VERSION` remains `33`)
  and no golden manifest changes (0 of 12 manifests move).

- Added: `SteppableFleet.snapshot_state(indices=None)` and
  `SteppableFleet.restore_state(state, seed=None)`. `snapshot_state`
  captures the selected dwellings, or the whole fleet when `indices` is
  `None`, as a compact binary `bytes` frame (a `HARESFS` header, a
  per-dwelling directory, each dwelling's checkpoint beside its runtime
  sidecar, and a trailing CRC-32/ISCSI); `restore_state` restores one,
  optionally re-deriving every restored dwelling's random streams for
  `seed`. A full-fleet restore rewinds the fleet's clock to the captured
  step and a subset restore restores in place only at the step at which
  it was captured, leaving unselected dwellings untouched; a restored
  fleet resumes the captured trajectory bitwise, including controls
  queued just before the capture and runtime grid, frequency and price
  overrides. Validation and ordinary restore failures refuse a
  malformed, corrupted or mismatched frame with the fleet unchanged; a
  panic or failed rollback poisons the fleet and later mutations fail
  closed. `indices` accepts a `Sequence[int]` (canonicalized into
  ascending order); a negative or out-of-range index raises `IndexError`,
  an empty or duplicate selection raises `ValueError`, a failed or
  corrupted dwelling or a fleet poisoned by a failed restore raises
  `HaresSimulationError`, and a poisoned internal lock raises
  `RuntimeError`. `set_grid_voltage_all`, `set_frequency_all`,
  `set_price_signal_all`, and `update_price_signal_all` now guard
  against a poisoned fleet and raise `HaresSimulationError` when it is
  poisoned.

- Changed: ground-coupled envelope physics. A below-grade
  `<FoundationWall>` now resolves through a typed SI construction and the
  ISO 13370:2017 steady-state and whole-basement periodic wall model, and a
  ground-coupled wall is split into its below-grade portion plus an outdoor
  above-grade strip with the attached windows and doors reattached to the
  strip, instead of the legacy `Soil-12in` / `*FicR` construction-table
  path that dropped the strip and scaled non-ground walls. A slab's
  whole-slab insulation now sits below the concrete capacitor, the StarMesh
  slab surface takes the exact Schur/Norton solar and radiant injection
  (including the surface-to-star radiation path), and a floor warmer than
  the zone air gains the conservative TARP upward buoyancy. Below-grade
  walls report `RValueSource::FoundationWallIso13370` (`"ISO 13370
  foundation wall"`) and are excluded from `EnvelopeScales`, matching
  slabs. `CHECKPOINT_VERSION` moves from `32` to `33` and the thermal
  snapshot schema from `3` to `4` (the snapshot now carries the
  pre-buoyancy input vector `floor_buoyancy_pre_u`), so a v32 checkpoint is
  refused. Nine of the eleven default `frame_golden` manifests and the DST
  `full_year_900s_dst` re-capture; `fleet_same_offset_300s` and
  `resstock_2025_fleet` stay bitwise identical. See
  [docs/python.md](docs/python.md) under "Numeric changes",
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md), and
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-048 and
  D-049.

- Fixed: ResStock CSV weather now simulates at the barometric pressure of each
  dwelling's resolved site elevation instead of the parse-time sea-level
  placeholder. The simplified CSV carries no pressure column, so the loader
  synthesized `101.325 kPa` and every runtime consumer read that shared vector,
  leaving a home at `988.0 m` about `12.6%` high in barometric pressure. A
  weather series now records whether its pressure is explicit (EPW, TMY3, PSM3,
  synthetic) or elevation-derived, and only the elevation-derived case resolves
  pressure from the site; explicit per-row pressure is unchanged bitwise. A
  direct parse's caller-supplied location now remains the fallback when a
  pre-parsed blueprint's HPXML omits those site fields. Weather and HPXML site
  parsing reject non-finite or out-of-range coordinates before using them as
  site metadata. Elevations outside the finite
  `[-500.0, 9000.0] m` range now fail closed at the input and evaluator
  boundaries. `CHECKPOINT_VERSION` remains `32`. Four
  golden manifests re-capture and the other eight, together with the OCHRE
  parity corpus, stay bitwise identical; the measured deltas are in
  [docs/python.md](docs/python.md) under "Numeric changes".

- Changed: the heat pump water heater sub-steps any timestep longer than
  `300 s` internally, so a coarse `900 s` or `3600 s` step no longer holds one
  thermostat dispatch across the whole step. A compressor that was off at the
  start of a step can start mid-draw, an active backup element is re-evaluated
  every `300 s` and can release as the tank recovers instead of being held at
  `4.5 kW` for the full outer step, and a draw larger than one tank volume is
  sliced across substeps instead of clipping at the single-step tank-volume
  clamp. Timesteps of `300 s` or less
  keep their existing single-step arithmetic bit for bit, so the 60 s OCHRE
  parity corpus and the 60 s and 300 s golden manifests are unchanged. Three
  900 s `cz4a_ashp_hpwh` golden manifests re-capture; see
  [docs/python.md](docs/python.md) under "Numeric changes".

- Changed: distributed wheels are now CPython Limited API (`abi3`) wheels
  tagged `cp312-abi3`, so one wheel per supported platform installs on both
  CPython 3.12 and 3.13 instead of one build per interpreter minor version. The
  extension build emits an interpreter rpath only for targets that embed
  `libpython` (Rust tests and benches), so shipped extensions never record
  the build host's Python library path and link no host `libpython`.

- Added: Python-implemented equipment. `hares.CustomEquipment` is a
  subclassable base class for a physical model written in Python, backed by
  the engine's own `Equipment` implementation. A subclass overrides
  `descriptor()` and `step(env, dt_s, ports)` and may override `ports`,
  `init`, `prepare_control`, `update_control`, `apply_control`,
  `validate_control`, `save_state`, `load_state`, `checkpoint_version`,
  `uses_rng_stream`, `reseed` and `reset_stochastic_state`; it stages port
  contributions through the transactional `StepPorts` handle and publishes
  declared telemetry with `set_output` / `clear_output` /
  `set_stored_energy_j`. `DwellingBlueprint.add_custom_equipment(factory)`
  registers a fresh-instance factory, `Dwelling.add_custom_equipment` and
  `Dwelling.replace_equipment` register or replace a built instance, and
  registration is refused once recording starts. The frozen typed views
  `EnvironmentView`, `ZoneView`, `WeatherView`, `GridView`,
  `ElectricalSummaryView`, `PriceSignalView` and `EquipmentInitContext`
  expose the step environment, and `hares.Signal` gains the
  `ChargePowerLimit` and `NonHvacZoneInput` variants so control hooks can
  pattern-match every dispatched signal. Declared telemetry enters the
  output catalogue as `equipment:{name}:{field}` at verbosity 0 with its
  declared unit and `unit_source = "telemetry_field"` metadata. Custom
  equipment state rides the dwelling checkpoint inside a validated,
  fingerprinted envelope without changing `CHECKPOINT_VERSION`, and a
  `VecDwellingGymEnv` row that fails carries the original Python exception
  under `info["step_exception"]` while its siblings step on. Version 1
  fails closed on fluid and custom-domain ports, site export allowances,
  island-forming sources and `Fleet` / `SteppableFleet`. `CHECKPOINT_VERSION`
  remains `32`, no checkpoint schema changes, and no golden manifest moves.

- Added: opaque sky cover estimation for ResStock AMY CSV weather. The
  simplified 8-column CSV carries no sky cover, so the loader hardcoded clear
  sky all year and over-cooled cloudy climates by `1.9 %` to `8.8 %` on
  annual cooling. A daytime row (`GHI >= 25.0 W/m^2`) now estimates the cover
  as `10.0 * (DHI / GHI)^2` tenths, dark runs of at most 48 hours (measured as
  dark-row count times the source step) interpolate linearly in time between
  the bracketing daytime estimates, and longer dark runs take EnergyPlus's
  missing-data default of `5.0` tenths. Optional authoritative `Horizontal
  Infrared Radiation Intensity` (valid in `(0, 700] W/m^2`) and `Opaque Sky
  Cover` (valid in `[0, 10]` tenths) CSV columns take precedence and fail
  closed on out-of-range values; `Total Sky Cover` never matches the opaque
  column. The estimate is location-independent, so the shared parsed-weather
  path needs no site geometry, and it cuts the mean sky-temperature error
  against measured infrared from `3.82` to `2.22 K` across 47 unique EPW
  reference files. `CHECKPOINT_VERSION` remains `32`, and the OCHRE parity
  corpus (all EPW weather) is bitwise unchanged. The four ResStock-CSV golden
  manifests re-capture; see [docs/python.md](docs/python.md) under "Numeric
  changes".

- Added: operable-window natural-ventilation control. Every operable
  window carries a validated control policy with four modes:
  `automatic_comfort` (the default; opens only above a configured
  `t_base_c` of `22.778` C with an outdoor humidity gate, optional
  outdoor temperature cutoffs, and a `max_ach` cap), `scheduled` (a
  stateless schedule driving the opening fraction, comfort gate off),
  `forced_open` (a fixed opening fraction), and `no_vent`. Every mode
  honors `UnavailablePeriod` availability and `close_on_hvac` (default
  `true`: the windows close while an indoor space-conditioning unit is
  calling or will deliver; see the interlock entry below). The policy
  is configured through the `[natural_ventilation]` synthetic TOML
  table, the `natural_ventilation` dwelling override, the Python
  `NaturalVentilationConfig` accepted by
  `Dwelling.from_hpxml(..., natural_ventilation=...)` and
  `DwellingBlueprint.from_hpxml(..., natural_ventilation=...)`, and
  `DwellingBlueprint.set_natural_ventilation(config)`; the resolved
  policy and its per-aperture AFN geometry read back from
  `Dwelling.resolved_model()["natural_ventilation"]`. Replay exports
  the policy into `overrides.json` and replays it bit for bit, and
  mid-run checkpoint resume matches the uninterrupted run exactly (the
  control state is step-local transient and rides no checkpoint). The
  interlock and the post-integration airflow diagnostic closure
  re-captured the golden manifests listed in their entries below.

- Added: operable windows close while an indoor space-conditioning unit
  is calling or will deliver: the `close_on_hvac` interlock (default
  `true`, opt-out on the natural-ventilation policy). The step pipeline
  previews each indoor unit's call without committing control state,
  sizes ideal capacity and integrates against the interlocked window
  state, re-solves once when the open-window solve produced flow and an
  ideal unit will deliver, and reconciles an actor control change with
  a lockout-preserving staging refresh. Ideal HVAC accepts load-fraction
  controls; an in-step shed reopens the windows without delivery, and a
  restoration closes them before sizing and integration. Water heaters
  and ventilation fans never close the windows. Seven manifests carry the
  per-dwelling HVAC/operable-window overlap and are re-captured:
  `consumer_shape_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_same_offset_300s`,
  `full_year_900s_dst`, `full_year_hourly`, and `resstock_2025_fleet`;
  the movement is recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Changed: the airflow sensible diagnostics (`infiltration_w`,
  `ventilation_w`, `natural_ventilation_w`,
  `combined_airflow_sensible_w`, and the per-zone infiltration shares)
  now close at the committed post-step zone temperature instead of the
  pre-step temperature, and `zone_air_balance_residual_w` reads the
  discrete coupling operator that actually stepped. This is a
  reporting-only change: temperatures, HVAC energy, electric/gas
  energy, and billing are bitwise identical on every manifest. The
  eleven metrics-bearing manifests are re-captured and attributed in
  the numeric log under [docs/python.md](docs/python.md).

- Fixed: `peak_power_kw.per_end_use` reported SI watts instead of
  kilowatts. The end-use peak accumulator holds watts (the unit its
  checkpoint section stores), and `finish()` copied it into the kW-named
  field unconverted, a 1000x mismatch against the field's contract, the
  sibling `peak_power_kw.rolling` and `grid_interaction_metrics` kW
  fields, and the frame's `* End Use Electric Power (kW)` columns. The
  peak now converts once to kW at the reporting boundary. The accumulator
  and checkpoint stay in watts (`CHECKPOINT_VERSION` stays `32`, restored
  checkpoints finalize in kW), a `NEG_INFINITY` sentinel still finalizes
  as `0.0`, and signed negative peaks pass through unclamped. Eleven
  golden manifests re-capture with only `peak_power_kw.per_end_use`
  moving (each nonzero entry scaling by exactly 1/1000); see
  [docs/python.md](docs/python.md) under "Numeric changes".

- Changed: reactive power now distinguishes the base SI `var` from the
  OCHRE reporting `kVAR`. `Unit::VoltAmpereReactive` is the SI `var`
  (identity conversion) and the new `Unit::KilovoltAmpereReactive` is
  `kVAR` (`/ 1000` and `* 1000`), so the diagnostics column
  `electrical_net_var` emits SI `var` instead of a `kVAR` value 1000
  times smaller, and the calibration Arrow metadata
  `hares:units["reactive_power_var"]` reads `var`. Every
  OCHRE/calibration `kVAR` reporting column keeps its `kVAR` unit and
  numeric values. The equipment telemetry key `reactive_power_kvar`
  keeps its legacy name and SI `var` numeric values.
  `Catalogue.to_json()`/`from_json()` now carry the
  `KilovoltAmpereReactive` variant name in place of the old
  `VoltAmpereReactive` spelling for the `kVAR` columns; the pre-1.0
  surface has no persisted catalogue files, so no migration is needed.
  `OutputVariable` now validates power and energy unit/kind pairing at
  construction (power kinds require power units, power units require
  `kind="power"`, energy kinds require energy units, and energy units
  require `kind="energy"` or `kind="quantity"`).

- Added: `Unit::KilovoltAmpereReactive` (`kVAR`), `"var"` and `"kVAR"`
  support in `Unit::from_symbol` (which continues to reject `"VAR"` and
  `"kvar"`), `TelemetryField::power_var` for custom equipment, and the
  Python `OutputVariable(unit="var")` declaration for actors.

- Added: standalone dehumidifiers convert an HPXML
  `IntegratedEnergyFactor` (IEF) rating to the AHAM 80 F energy factor and
  rated capacity. A new `dehumidifier_type` config field (`portable` or
  `whole-home`) selects the 10 CFR 430 Appendix X1 test condition, and the
  raw Winkler (2011) curves divide the capacity and the efficiency so a step
  at the test condition recovers the stated rating. An explicit
  `energy_factor` still takes precedence. The conversion does not infer an
  off-cycle parasitic draw from the composite IEF. An IEF-only rating with no
  `dehumidifier_type` now fails closed, as does a `<Dehumidifier>` placed
  under `Systems/HVAC` rather than `BuildingDetails/Appliances`.

- Changed: standalone dehumidifiers now use the raw Winkler (2011) capacity
  and energy-factor curves without rated-point renormalization, the
  OpenStudio-HPXML part-load curve `PLF = 0.90 + 0.10 * PLR`, and inclusive
  10 to 40 C compressor operating limits. The `min_operating_temp_c` and
  `max_operating_temp_c` fields are now three-state: omitted applies the
  default limit, an explicit `null` (JSON or programmatic config) disables
  that lockout, and a number overrides the limit. Finite non-positive curve
  outputs stop moisture removal and on-cycle power for the step while
  preserving the configured off-cycle parasitic load; non-finite inputs fail
  closed.

- Fixed: the heat pump water heater's compressor performance curves.
  The COP and capacity curves now evaluate over an inlet wet-bulb domain
  of `(0.0, 100.0)` C instead of `(5.0, 45.0)` C, matching
  OpenStudio-HPXML and EnergyPlus curve domains (HARES keeps the `0.0 C`
  lower bound from OpenStudio-HPXML and EnergyPlus, diverging from OCHRE's
  unclamped negative evaluation), so cold- and hot-side operation no
  longer clamp to the 5.0 C or 45.0 C polynomial. An inoperable COP or
  capacity curve output (COP below the First-Law `1.0` minimum,
  nonpositive capacity, or non-finite values) now locks the compressor out
  at the control layer, shutting the evaporator fan off, bypassing the
  minimum-on-time, and handing off to backup when installed, and the step
  contributes zero compressor power and zero heat delivery instead of
  dividing by a near-zero or `1e-6`-clamped COP. The first actual
  curve-driven lockout emits one structured warning per run or restore
  (carrying the lockout reason and raw curve values), and infinite COP
  curve outputs report `0.0` telemetry rather than clamping `+Inf` to
  `8.0`. `CHECKPOINT_VERSION` remains `32` and `HPWH_CHECKPOINT_VERSION`
  remains `6`, with no checkpoint schema changes. The DST full-year golden
  manifest re-captures; see [docs/python.md](docs/python.md) under
  "Numeric changes".

- Added: HPXML `<Overhangs>` window shading. A vertical window whose
  `<Overhangs>` declares a positive depth and both window distances now
  receives the exact 2D infinite-width overhang shading on its beam and
  sky-dome plane-of-array irradiance and on its exterior longwave sky
  view, with the horizon band, ground reflection and angle-of-incidence
  and glazing IAM unchanged. The geometry is resolved once at parse: a
  zero-depth overhang normalizes to no shading without a warning, an
  overhang with an invalid depth or no window distances degrades to no
  shading with one structured warning, a skylight or programmatic
  non-vertical window stays unshaded with a warning, and an active
  overhang suppresses an
  `<ExteriorShading>` of
  `"external overhangs"` or `"awnings"` so the same shade is not removed
  twice. The resolved model exposes the geometry as `ResolvedWindow.overhang`
  and `resolved_model()["windows"][i]["overhang"]`. All eleven overhung
  `frame_golden` manifests are re-captured; the movements are recorded in
  the numeric log under [docs/python.md](docs/python.md), and the physics
  is recorded under [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md)
  and [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-045.

- Added: low-load and minimum-runtime guards on seasonal HVAC COP
  metrics. `SimulationConfig` gains `metrics_min_hvac_runtime_fraction`
  (default `0.01`, a fraction of the run's timesteps) and
  `metrics_min_hvac_delivered_j` (default `3600000.0`, one kWh of
  delivered HVAC energy), both validated fail-closed: the fraction must
  be finite in `[0.0, 1.0]` and the energy finite and non-negative.
  `EfficiencyMetrics` gains `hvac_heating_runtime_fraction` and
  `hvac_cooling_runtime_fraction`, the share of the run's timesteps on
  which each side actually delivered thermal power (null when the
  dwelling has no such equipment or the table omits the delivered or
  per-side electric column), and `hvac_cooling_seasonal_eer`, the
  guarded cooling COP times `3.412141633` BTU/h per W (null whenever
  the cooling COP is null). A seasonal heating or cooling COP is now null when its side's
  runtime fraction or delivered energy falls below its guard, so
  standby electric draw no longer reports a bogus `0.0` cooling COP on
  runs where the compressor never delivered; previously such a home
  reported `hvac_cooling_cop` of `0.0`. `hares.metrics_from_table`
  gains keyword-only `metrics_min_hvac_runtime_fraction` and
  `metrics_min_hvac_delivered_j` overrides; guard values outside their
  valid range raise `ValueError`, while an invalid
  `setpoint_deadband_c` continues to raise `HaresSimulationError`.
  `CHECKPOINT_VERSION` bumps from `31` to `32`: the checkpoint now
  carries the two HVAC active-step counters alongside the rest of the
  metrics state. The eleven metrics-bearing `frame_golden` manifests are
  re-captured; `resstock_2025_fleet` is not re-captured and remains
  bitwise unchanged. The movements are recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Fixed: `BatteryManagementActor`'s `BmsMode::SelfConsumption` surplus
  deadband is now evaluated consistently in SI watts across both the primary
  `decide` pass and the PV re-evaluation pass (`adjust_for_pv`). Previously
  `decide` converted `surplus_deadband_w` to kilowatts before comparing
  against a watt surplus while `adjust_for_pv` compared in watts, shrinking
  the primary deadband by 1000x and letting the two passes disagree. In
  addition, when hysteresis holds `self_consumption:discharge` across a
  non-negative surplus inside the deadband under export-restricted rules
  (`Disabled` and `SolarOnly`), the emitted `PowerSetpoint` now clamps its
  discharge magnitude to `[0.0, max_discharge_w]` and normalizes zero to
  `+0.0 W` instead of inverting sign into a positive charge setpoint or
  emitting `-0.0 W`. `CHECKPOINT_VERSION` remains `31`, no checkpoint schema
  or version changes, and no golden manifest moves.

- Fixed: the electric resistance water heater's setpoint ramp advanced
  three times per timestep. `update_control` now previews the ramped setpoint
  without mutating committed state and `step` commits exactly one
  `rate * dt` step, so `max_setpoint_ramp_rate_c_per_min` bounds a ramped run
  at its configured rate instead of three times it. Demand-response setbacks,
  `UnavailablePeriods` freeze protection, `thermal_release()` behavior, and
  the coarse-step ideal-capacity and tempered-draw setpoints are unchanged.
  `CHECKPOINT_VERSION` remains `31`, no checkpoint schema or version changes,
  and no golden manifest moves.

- Fixed: the storage water heater tank jacket R-value. `apply_jacket_r_value`
  now applies the exterior blanket to the cylindrical side wall only, in
  parallel with the unjacketed end caps, fittings, and flue paths, replacing
  the previous formula that put the blanket in series with the entire tank
  `1 / ua_w_per_k` (incorrectly wrapping the end caps and the gas central flue
  loss). The pre-jacket side-wall resistance is the factory foam (2-inch
  standard, or 1-inch on fuel-fired tanks below EF 0.7, classified from the
  same raw EF/UEF authority the gas `skin_loss_fraction` uses) plus the
  interior and exterior surface films. A high-EF tank whose effective
  whole-tank resistance exceeds that factory skin resistance has its pre-jacket
  side-wall conductance capped at its area-weighted share, keeping the adjusted
  UA positive instead of going negative or unphysical.
  Invalid jacket inputs (non-finite or negative UA or jacket R, or non-finite
  or non-positive dimensions or derived areas) fail closed naming the
  offending field and value, and a missing or zero jacket stays a bitwise
  no-op. `CHECKPOINT_VERSION` remains `31`, no
  checkpoint schema or version changes, and no golden manifest moves. See
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Changed: the psychrometric inversions and the DX cooling coil's
  apparatus dew point solves are exact. Dew point, wet bulb from humidity
  ratio, the coil SHR's saturated-enthalpy residual and the coil bypass
  factor's humidity-ratio residual now solve by a certified safeguarded
  Newton solver with analytic saturation derivatives to a `1e-10 C` root
  tolerance, replacing a `0.01 C` bisection in the dew point and wet
  bulb inversions, a 50-iteration secant/perturbation coil SHR solve
  seeded at the entering dew point with a 1e-5 relative-step tolerance,
  and a 100-iteration coil bypass-factor solve seeded at the outlet dew
  point with a 1e-3 relative-residual tolerance. Invalid psychrometric
  inputs fail closed as `NaN`. The coil solvers reject non-finite or
  out-of-range inputs, entering air at or above its saturation
  temperature, and an uncertified triple-point slit with equipment errors
  where the legacy loops could stall or silently return an approximate
  value. Nine golden manifests re-capture: seven have a cooling coil that
  solves a root in their window, and two move through the heat pump water
  heater's wet bulb input. The movement's attribution is in
  [docs/python.md](docs/python.md) under "Numeric changes".

- Changed: HVAC equipment control splits into a non-committing
  `Equipment::prepare_control` pass (Step 1c) and a single committing
  `update_control` pass (Step 2a). Previously every thermal HVAC unit ran
  its full control transition twice per timestep, which advanced the
  heat-pump electric-resistance hard and soft lockout clocks twice per
  step (making the declining-temperature natural release unreachable),
  double-counted the thermostat cross-tier deadband diagnostics, and
  erased a `LoadFraction` an actor dispatched between the two passes. The
  single commit restores the once-per-step ER lockout timing, the natural
  soft-lockout release, and the same-step actor `LoadFraction` scaling with
  automatic next-step recovery; two-speed cooling now reads the previous
  step's zone temperature for its wrong-way check. `economizer_shoulder_season`
  is re-captured with `health.cross_tier_deadband_events` 2688 to 1344; the
  movement is recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Added: dwelling-level equipment overrides now target one unit of a
  multi-instance class by its canonical instance name (`"PV #1"`,
  `"PV #2"`, ...), beside the existing wildcard (`all` or `*`) and class
  name keys. Layers apply in ascending precedence: wildcard, then class,
  then instance, each later layer winning field by field, and an
  instance key validates against its class's schema.
  `Dwelling.equipment_names()` lists the assembled instance names beside
  the separately accepted class names; an unknown key (a numbered name on
  a single-unit home, an ordinal past the last unit) or a key colliding
  with a reserved override key (`all`, `*`, `envelope`) or matching
  multiple ambiguous targets fails the build closed naming the key.

- Changed: `RunMetrics.comfort_hours` and `RunMetrics.unmet_load_hours`
  now measure the run's real thermostat band, and the v2 `"Unmet HVAC Load
  (C)"` frame column is populated with the signed indoor gap. Both metrics
  were previously `null` on every run: the calculator looked up four column
  names HARES never emits, required both a heating and a cooling axis, fell
  back to the Ground and Attic temperatures, and gated the unmet hours on a
  rated-capacity telemetry key nothing publishes, so its setpoint plan never
  resolved. The equipment boundary now exposes each HVAC unit's typed
  thermostat setpoint state, and the recording and the metrics both resolve
  the emitted scheduled and runtime setpoint chain per axis: a runtime
  override wins over the schedule, a valid `0.0 C` override is a real bound,
  the disabled `-999.0`/`+999.0` sentinels switch an axis off, a null
  unserved axis beside a valid one is not partial data, and a non-finite
  runtime marks the row partial without falling back. Control shortcuts
  that suppress delivery still resolve the current schedule row rather than
  reusing the preceding step's tier, and schedule-based demand response
  composes its offset only after that current row is resolved. The metrics
  read the exact `"Temperature - Indoor (C)"` zone and apply the config's
  `setpoint_deadband_c` or its `1.0 C` default; a negative or non-finite
  deadband fails closed, and the rated-capacity gate is gone, so a home that
  cannot meet its band reports the full gap.
  `RunMetrics.rows_with_partial_setpoint_data_fraction` reports the share of
  rows carrying non-finite setpoint data. `CHECKPOINT_VERSION` bumps from
  `30` to `31`. All twelve `frame_golden` manifests are re-captured; the
  movements are recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Fixed: storage water heater tank heat loss and gas water heater jacket
  accounting. `StratifiedTank` now partitions its configured `ua_w_per_k`
  into the side walls and the two end caps, so the per-node conductances sum
  to exactly `ua_w_per_k` (previously each end cap added a further 10 percent,
  over-counting every storage water heater's jacket conductance by 20 percent
  at two or more nodes); an explicit `ua_end_cap_w_per_k` is validated
  fail-closed. The gas water heater's `skin_loss_fraction` is classified from
  the raw EF/UEF (OCHRE's `0.70`/`0.80` cutoffs giving
  `0.64`/`0.91`/`0.96`) rather than the burner
  conversion efficiency, its zone jacket heat is the signed post-step
  `tank.skin_loss_w() * skin_loss_fraction`, and `tk::SKIN_LOSS_W` is
  published once through the same writer so it can no longer disagree with
  the `JacketLoss` thermal port. Coarse-step (`dt >= 300 s`) resistance water
  heater ideal-capacity sizing now targets the effective setpoint, so
  demand-response setbacks and `UnavailablePeriods` freeze protection apply at
  coarse timesteps as they already did at fine ones. All twelve `frame_golden`
  manifests and the CZ4A diagnostics snapshot are re-captured;
  `CHECKPOINT_VERSION` remains `30` and the movements are recorded in the
  numeric log under [docs/python.md](docs/python.md).

- Changed: HPXML duct leakage is now charged exactly once. The ASHRAE 152
  duct distribution efficiency path already folds the fan-on infiltration
  interaction into its load factor for both `Percent` and `CFM25` ducts,
  so an HPXML-built dwelling no longer also receives the same leakage as a
  dynamic per-step infiltration; the thermal solver's
  `supply_duct_leakage_m3_s` and `return_duct_leakage_m3_s` fields remain
  available for standalone non-DSE models and stay `0.0` for HPXML
  dwellings. The standalone duct-leakage superposition now evaluates the
  ASHRAE 152 interaction in the IP units for which the standard defines its
  empirical `1.5` and `0.67` exponents, instead of evaluating them directly
  in SI. `CFM25` leakage presence is now tracked per duct, so an explicit
  `CFM25` measurement (including `0.0` for tight ducts) overrides a stale
  fraction and suppresses the zone-type default leakage class, and
  independent `Percent` and `CFM25` ducts on one side add their resolved
  fractions and fail closed outside `[0, 1)`. Nine `Percent`-ducted golden
  manifests are re-captured with a small fall in heating draw
  (`consumer_shape_900s` heating 1529.75 to 1527.13 kWh, `full_year_hourly`
  7920.46 to 7919.91 kWh, `full_year_900s_dst` 9908.08 to 9904.34 kWh,
  `economizer_shoulder_season` 216.14 to 216.12 kWh, `weather_wrap_900s`
  282.66 to 282.62 kWh, `month_boundary_billing_3600s` 650.01 to 649.96 kWh,
  `leap_year_february_900s` 190.21 to 190.20 kWh, `der_pv_battery_ev_900s`
  7.0318 to 7.0316 kWh, and `fleet_mixed_offset`'s `bldg0176227` home
  57.58 to 57.52 kWh); `der_pv_battery_900s`, `fleet_same_offset_300s` and
  `resstock_2025_fleet` stay bitwise identical. `CHECKPOINT_VERSION`
  remains `30` and the public Rust and Python APIs are unchanged. See
  [docs/python.md](docs/python.md) under "Numeric changes" and
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Changed: single-speed air-source heat pumps (`ASHP`/`MSHP` heater and
  cooler) now resolve their seasonal `HSPF` to the 47 F gross rated
  compressor `COP` through the OpenStudio-HPXML regression instead of
  `3.412141633 / HSPF`, which treated seasonal losses (cold-weather
  degradation, defrost, indoor fan power, cycling) as if they were the
  47 F gross point and biased the rated compressor EIR high by roughly
  52%. The same change raises the reported heating `COP` and lowers the
  heating electric draw; a non-finite or non-positive `HSPF`/`HSPF2` now
  fails closed. In coarse-timestep ideal mode the backup electric
  resistance fills the exact thermal residual after heat-pump capacity
  and indoor fan heat instead of firing its full rated capacity, removing
  the 15-minute square-wave backup spikes and the zone overshoot they
  caused; ER-only operation reports `runtime_fraction = 0.0` with
  `cop = None`. Five golden manifests are re-captured; the movement is
  recorded in the numeric log under [docs/python.md](docs/python.md).

- Added: daylight-saving civil-clock schedule shifting. A home declaring
  `<DSTObserved>true</DSTObserved>` in its HPXML (with optional extension
  DST begin and end dates) reads its synthetic annual schedules, HPXML
  thermostat setpoints, time windows, monthly schedule multipliers,
  time-of-day actors, battery management, EV charging and water-heater
  draw tracking through local civil time, shifted one hour inside its
  daylight-saving window, while weather, solar, water mains temperature,
  report timestamps and the RL clock stay on local standard time. The
  rule resolves by precedence: an explicit `civil_timezone` (now always
  accepted, validated eagerly as an IANA zone) supplies that zone's civil
  clock, the new `SimulationConfig.daylight_saving` field (`"hpxml"` by
  default, or `"off"` to force standard time) overrides the home's
  declaration, and an unresolvable daylight-saving rule fails closed with
  a typed error. The `dst` Cargo feature is retained as a no-op
  compatibility selector. Five `frame_golden` manifests whose runs cross
  a daylight-saving window are re-captured; the movements are recorded in
  the numeric log under [docs/python.md](docs/python.md) and the
  divergence from OCHRE's fixed-offset schedules is recorded as D-044 in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md).

- Changed: electric resistance heating now derives its energy input from
  the reciprocal of the rated efficiency. `ElectricFurnace`,
  `ElectricBoiler` and `ElectricBaseboard` had stored the efficiency
  itself as the EIR, so a unit rated below 100 percent drew less
  electricity than the heat it delivered; the EIR is now `1 / eta`, a
  non-finite or out-of-domain efficiency or EIR fails closed at
  construction, at `validate()` and at `init()`, and a Python resistance
  constructor carries the direct `eir` so an autosized rebuild preserves
  it instead of re-reading it as `heating_efficiency`.

- Changed: `GasFurnace` and `ElectricFurnace` now model the specific fan
  power their HPXML `<extension><FanPowerWattsPerCFM>` states. The
  parser converts the value to the SI `fan_power_w_per_m3_s` field at the
  input boundary and gives it precedence over `<FanPowerWatts>` and over
  the average watts from `<ElectricAuxiliaryEnergy>`, which now divides
  by `2080 h` (ANSI/RESNET/ICC 301-2019 4.4.6) instead of `8760 h`. A
  furnace that declared `FanPowerWattsPerCFM` previously fell back to the
  `0.365 W/CFM` default, understating a `0.5 W/CFM` fan's electricity by
  27 percent (and reporting a nonzero fan for a `0.0 W/CFM` gravity
  furnace); the declared value now reaches the model, and `0.0` is
  preserved.

- Changed: `GasFurnace` and `GasBoiler` carry their typed combustion
  fuel. HPXML oil, propane, wood, coal and wood-pellet heating systems
  previously mapped onto the gas classes with `FuelType::Gas` hardcoded
  on the descriptor, the fuel port and `CoreOutput`; the resolved
  `fuel_type` now follows the input on all three, the electric and
  no-fuel variants fail closed, and an autosized rebuild preserves the
  declared fuel. The step result's historical `gas_power_w` channel and
  the recorded `Total Gas Power (therms/hour)` column now sum every
  combustion fuel, matching the per-equipment columns.

- Changed: the boilers scale their circulation pump by the step's duty.
  `ElectricBoiler` and `GasBoiler` drew the full rated pump whenever they
  delivered heat; the draw now follows the duty cycle (`duty` for the
  electric boiler, `plr` for the gas boiler), so the pump electricity,
  its reactive power and the gas boiler's jacket heat track the delivered
  heat, while discrete cycling at sub-five-minute steps still draws the
  full rated pump or nothing.

- Added: the keyword-only `fuel_type` on `GasFurnace` and `GasBoiler`
  (a `FuelType`, defaulting to natural gas, rejecting `FuelType.Electric`
  and `FuelType.NoFuel`), and the keyword-only `fan_power_w_per_m3_s` on
  `GasFurnace` and `ElectricFurnace` (a finite non-negative
  `W/(m^3/s)` specific fan power). Both are exposed as read-only
  properties beside the existing `fan_power_w`. The equipment reference in
  [docs/equipment/hvac.md](docs/equipment/hvac.md) describes the
  resolved physics, and the numeric movements are recorded under
  "Numeric changes" in [docs/python.md](docs/python.md).

- Changed: an HPXML `<AirDistribution>` that declares several same-side child
  `<Ducts>` elements now apportions its `<DuctLeakageMeasurement>` across them
  instead of copying the full measurement onto each. Supply and return are
  apportioned independently in proportion to effective duct area
  (`DuctSurfaceArea` scaled by an explicit `extension/DuctSurfaceAreaMultiplier`),
  or by `FractionDuctArea` scaled by the same multiplier when no sibling
  declares an area. A conditioned sibling receives no share when an
  outside-conditioned sibling exists, and a valid nonthermal outside-conditioned
  location (such as `exterior wall`) stays in the denominator before its
  existing excluded-duct warning, so excluded leakage is never renormalized
  onto modeled zones. A missing, mixed, or zero-total apportionment basis now
  fails parsing closed with a typed error instead of silently double-counting.
  `DuctSystem.surface_area_m2` is now the effective area after the multiplier
  (bitwise unchanged when the multiplier is absent or `1.0`). All twelve
  `frame_golden` manifests remain bitwise identical.

- Changed: DX cooling now evaluates its sensible heat ratio (SHR) at the
  stage bracket's steady full-on capacity and matching airflow, at the
  post-fan-shaft-heat entering air, instead of at the part-load-scaled
  delivered capacity. A humid coil therefore keeps removing latent heat at
  part load instead of collapsing toward a dry coil: the assembled
  humid-climate mini-split cooler moves from the broken low-latent summer regime to about
  17% of its coil cooling. A fractional multi-speed bracket evaluates the low and high
  stages independently and blends the SHRs linearly, matching EnergyPlus
  and OCHRE, and a zero delivered capacity (a latched hold or a full
  economizer free-cooling credit) skips the coil solver and rests its
  diagnostics on the entering air. The constant-fan Henderson-Rengarajan
  (1996) latent-degradation correction is removed: it applied only to
  continuous-fan operation, which the cycling-AUTO residential DX units
  this codebase builds never reach, and the reported SHR already came from
  the coil physics. Seven cooling-active golden manifests are re-captured
  and the other five stay bitwise identical; the movement is recorded in
  the numeric log under [docs/python.md](docs/python.md).

- Changed: HPXML water heater resolution and the heat pump water heater's
  physics. `<HeatingCapacity>` (thermal output) now reaches
  `compressor_power_w` instead of `backup_element_power_w`,
  `<BackupHeatingCapacity>` reaches `backup_element_power_w` (an explicit
  `0` is preserved for a backup-less 120 V unit, and an omitted element keeps
  the `4500 W` default), and `<HPWHOperatingMode>` reaches the hybrid /
  heat-pump-only control mode; non-positive compressor capacities, negative
  backup capacities, non-finite capacities, and unsupported modes fail closed.
  An omitted compressor capacity autosizes from the effective rated COP as
  `500 * cop_eff * autosize_factor` rather than the electric-resistance
  first-hour rating. The unit now senses its COP
  and capacity curves at the condenser-weighted lower-tank temperature from
  the OCHRE 12-node calibration projected onto its node count (the 6-node
  layout is `[0,0,5,25,45,35] / 110`) instead of the whole-tank average, and
  its tank-temperature curve domain widens to `(0.0, 100.0) C` so cold
  post-draw water is no longer clamped at `20 C`. `hp_only_mode` suppresses
  the backup element while the compressor is available, ambient lockout runs
  an available backup element even in heat-pump-only mode, and a unit with a
  zero backup element never enters `BackupElement` mode. Four `frame_golden`
  manifests carry an HPWH and are re-captured; the movements are recorded in
  the numeric log under [docs/python.md](docs/python.md).

- Changed: HPXML `<DuctLocation>` values are now classified by exact match
  against the 29 HPXML `DuctLocation_simple` schema values rather than
  substring checks. Unconditioned spaces such as `"basement - unconditioned"`,
  `"crawlspace - unconditioned"`, `"attic - unconditioned"`, and
  `"garage - unconditioned"` now route to their modeled unconditioned thermal
  zone instead of being misclassified as conditioned, and `"living space"` now
  routes to the conditioned zone instead of falling through to outdoor. An
  unrecognized `<DuctLocation>` value or a duct targeting a modeled thermal
  zone the building does not declare now fails parsing closed with a typed
  error; a valid nonthermal location (such as `"under slab"` or `"outside"`)
  or an omitted `<DuctLocation>` records a structured `"hpxml"` warning and
  excludes the duct from ASHRAE 152 DSE instead of attaching it to a
  fabricated zone. The resolver also skips `InsideConditionedSpace` ducts
  directly, so neither location contributes duct losses or leakage-induced
  infiltration. All twelve `frame_golden` manifests remain bitwise identical.

- Changed: a slab floor's ground coupling is now the ISO 13370:2017
  reduced annual-harmonic model instead of the legacy F-factor perimeter
  method with the convection-only film subtraction. The legacy path
  over-coupled every slab to the ground (a 7 ft heated basement slab
  resolved about `99 W/K`, while a 1,200 ft2 slab-on-grade reached about
  `1.76x` its ASHRAE F-factor nominal) and drove it from the 0.5 m shallow
  ground node; the new model resolves the floor's steady and periodic
  conductance from the floor build-up and edge insulation and drives the
  ground temperature at an equivalent Kusuda depth. Declaring both
  exterior-horizontal and partial under-slab edge insulation is a
  slab-scoped construction error because the reduced model has no rule for
  composing two horizontal placements; whole-slab insulation remains
  composable with an edge layer. A slab boundary's resolved read-back now
  reports `r_source == "ISO 13370 slab"` with no LUT layers, replacing the
  legacy `"F-factor slab"` source. Winter heating falls and cooling moves
  in either direction by fixture; the ten moving slab-bearing golden
  manifests are re-captured while `resstock_2025_fleet` and
  `fleet_same_offset_300s` stay bitwise identical. The legacy scalar `f2_coefficient` is retained only for
  backwards compatibility and delegates to the ASHRAE 90.1 Table A6.3.1-1
  `24 in. vertical` row. `CHECKPOINT_VERSION` bumps from `29` to `30`. See
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) D-043 and
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Changed: the heat pump water heater now draws its domestic hot water
  and reads its mains temperature from the same per-step schedule sources
  as the other storage water heaters, so a home's fixture draw no longer
  bypasses it and the mains temperature tracks the weather across the
  year instead of freezing at initialization. It scales its COP curve
  directly (the `cop_curve_is_normalized` default is now `false`), so a
  unit rated `cop_rated` reports `cop_rated * cop_curve(wet_bulb,
  tank)`, and its `MutuallyExclusive` backup element fires at
  `setpoint - 13.0 C` (was `8.0 C`) and latches until the call for heat
  ends. Four `frame_golden` manifests carry an HPWH and are re-captured;
  the movements are recorded in the numeric log under
  [docs/python.md](docs/python.md). The fixture-draw and
  mains-temperature schedule wiring is recorded as D-017 in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md).

- Added: the electrical sub-bus and inline UPS surface. Every electrical
  equipment constructor accepts `electrical_bus_id` (a non-negative integer,
  `None` for the main utility service bus), and `Equipment.electrical_bus_id`
  reports the resolved bus. `Battery(backed_buses=..., bypass_mode=...,
  pass_through_limit_w=..., bypass_efficiency=..., bypass_charge_limit_w=...,
  island_transfer=...)` configures a UPS that passes its downstream loads
  through while its input is live and islands its backed buses on stored
  energy on input loss, composing with the DC-coupled `dc_pv` block and the
  resolved `ElectricalService`; a downstream load above `pass_through_limit_w`
  fails the step closed before any state-of-charge mutation. The frozen
  `IslandTransfer` value (`IslandTransfer.step_lag()` and
  `IslandTransfer.immediate(switchover_ms)`) selects the one-step legacy lag
  or a transfer within the outage's own step. `Dwelling.latest_env()` carries
  a per-bus `grid_buses` list on a multi-bus dwelling, and the conditional
  `Bus {id}` output columns record per-bus power, voltage, energization, and
  switchover-unserved energy. The configuration and physics are described in
  [docs/outage-behavior.md](docs/outage-behavior.md) and
  [docs/python.md](docs/python.md).

- Changed: HPXML `<DuctLeakage><Units>Percent</Units>` is now read as
  the dimensionless fraction HPXML defines, not a percentage. The parser
  had divided every `Percent` value by 100, under-counting supply and
  return duct leakage 100 times, which raised the ASHRAE 152 duct
  distribution efficiency toward unity, suppressed duct loss, and reduced
  the duct-imbalance infiltration term. The `<TotalOrToOutside>`
  element is now required and
  validated per `<AirDistribution>`, and a missing `<Units>`, `<Value>`
  or `<TotalOrToOutside>`, an out-of-range fraction, an unrecognized
  unit, or a `"total"`-only measurement with no paired `"to outside"`
  reading fails closed with a typed error instead of resolving a silent
  default. Raw equipment duct leakage fractions use the same fail-closed
  domain, and a degenerate ASHRAE 152 configuration that produces a
  non-finite DSE returns a typed physics error instead of reporting no
  distribution loss. Nine golden manifests are re-captured; the movements
  and the three bitwise-identical manifests are recorded in the numeric log
  under [docs/python.md](docs/python.md).

- Changed: `TanklessWH` now tempers its fixture draw to a `40.6 C` delivery
  temperature by default (matching the four storage water heaters and OCHRE),
  so for `T_mains < T_fix < T_set`, a within-capacity fixture draw burns
  `(T_fix - T_mains) / (T_set - T_mains)` of the fuel the previous
  setpoint-delivery model burned; the wet appliances' hot-water draw stays
  untempered. `TanklessWaterHeaterConfig` exposes the typed
  `fixture_delivery_temp_c` override (absent keeps `40.6 C`, negative and
  non-finite values fail closed), wired through HPXML resolution, Python
  dwelling construction's `overrides=` channel, and every explicit struct
  literal. A draw beyond the unit's capacity now caps thermal output at
  capacity and solves the coupled thermostatic-mixing-valve and
  heat-exchanger equilibrium in closed form, keeping the outlet temperature
  continuous across diluted and full-hot operation when appliance flow makes
  that outlet unique. An ambiguous fixture-only capacity boundary retains
  setpoint priority. Every non-firing step reports the inlet temperature rather than
  the setpoint.
  Non-electric tankless standby parasitic electricity resolved from HPXML
  now uses OCHRE's bedroom-indexed
  `5 + 60 * on_time_frac` W default for every non-electric unit (previously
  gas only), overridable with `parasitic_power_w`; direct typed construction
  without that field uses `0.0 W`. `TANKLESS_WH_CHECKPOINT_VERSION`
  stays `3`, `CHECKPOINT_VERSION` stays `27`, and all twelve `frame_golden`
  manifests remain bitwise identical. The divergence from OpenStudio-HPXML's
  zero standby stub is recorded as D-042 in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md).

- Changed: window absorbed-inward solar is no longer multiplied by the
  inward-flowing fraction twice. Standard glazing optics give `SHGC = tau
  + N_i * alpha_sol`, so `SHGC - tau` is already the inward-flowing
  absorbed fraction and the true glass absorptance is `(SHGC - tau) /
  N_i`; HARES had treated `SHGC - tau` as the raw absorptance and applied
  `N_i` again, dropping the `1 - N_i` share of every window's absorbed
  solar and under-weighting the window's share of the interior diffuse
  and lighting pool. The solver now delivers `through_glass_w +
  absorbed_zone_w == area * SHGC * poa` for both seasons, and invalid
  glazing optics (a non-positive or out-of-range inward fraction, or a
  diffuse transmittance plus recovered absorptance above 1.0) fail closed
  at construction instead of reaching a silent clamp. Windowed dwellings
  gain solar: cooling rises and heating falls. All twelve golden
  manifests are re-captured; the movements are recorded in the numeric
  log under [docs/python.md](docs/python.md).

- Added: first-principles ERV latent recovery for HPXML mechanical
  ventilation. A whole-building `VentilationFan` declaring recovery ratings
  now gets its core effectiveness from the HVI Publication 920 / CAN-CSA
  C439 inversion of those ratings (with the fan power split evenly between
  the airstreams and the latent axis paired with the after-fan outlet
  station), replacing the legacy `TRE - SRE` subtraction that modelled zero
  latent recovery whenever `TRE <= SRE`. The adjusted rating elements
  `AdjustedSensibleRecoveryEfficiency` and `AdjustedTotalRecoveryEfficiency`
  are parsed, and the recovery ratings are validated fail-closed against
  the OpenStudio-HPXML per-metric rules: an HRV declares exactly one
  sensible rating and no total rating, an ERV exactly one of each, and a
  fan without a heat-recovery core declares none. On an HRV, ERV, or balanced
  fan, an omitted `<FanPower>` defaults to the ANSI/RESNET 301 `1.0 W/CFM`. The
  `<FanType>balanced</FanType>` mapping now resolves to a dedicated
  balanced ventilation type with zero recovery, no bypass and no defrost
  instead of silently inheriting the HRV default's 70% recovery. Central fan
  integrated supply now resolves as a coreless supply fan rather than passing
  through the unrecognized-type HRV fallback. The derivation is recorded as
  `D-041` in
  [docs/alignment/DIVERGENCES.md](docs/alignment/DIVERGENCES.md) and
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md). Golden manifests
  are unchanged.

- Changed: a gas storage water heater no longer burns a phantom
  standing pilot when neither a pilot power nor an ignition type is
  configured. The standard HPXML `<WaterHeatingSystem>` and the Python
  `GasWaterHeater` declare neither, so an unconfigured `GasWH` now
  resolves `pilot_power_w = 0.0`; an explicit `ignition_type =
  "standing pilot"` selects 450 Btu/h, an electronic-ignition spelling
  selects zero, and an unrecognized spelling fails closed instead of
  silently burning fuel. The configured pilot now cycles off with the
  burner above the auto-resetting `max_tank_temp_c` high limit and its
  uncaptured combustion heat exits via the central flue rather than the
  zone. An HPXML `<PilotPower>` element with an unrecognized `units`
  attribute now fails closed at resolution instead of substituting a
  default. Three golden manifests are re-captured; the movements and the
  nine bitwise-identical manifests are recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Changed: an HPXML-built ducted HVAC system now deposits its sensible
  duct losses into the modeled unconditioned duct zone instead of
  discarding them. A gas furnace, electric furnace, central air
  conditioner or air-source heat pump whose ducts run through an attic,
  garage or crawlspace previously resolved with no duct zone, so its
  `envelope_loads_kwh.duct_loss_kwh` stayed at 0.0 and the conditioned
  zone carried the full delivered load; the resolved zone now reaches the
  typed configuration on both the heating and cooling arms, including
  after an autosize rebuild, so the signed duct-zone loss and the
  corresponding conditioning load are reported. `Net Sensible Heat Gain - Indoor (W)`
  no longer adds the unconditioned duct loss (the solver never injects it
  into the indoor zone) and now excludes the all-zone jacket-loss
  diagnostic, so a garage water heater's jacket loss no longer enters the
  indoor balance. The `Duct Loss Heat Gain - Indoor (W)` frame column and
  `envelope_loads_kwh.duct_loss_kwh` keep reporting the signed
  unconditioned duct-loss total. When a custom HVAC configuration sends
  post-DSE heat to a basement that is also its duct zone, those surfaces
  now count only the actual duct-loss share rather than including the
  basement delivery; total zone delivery is unchanged. The HVAC thermal
  consistency check now conserves each unit's post-DSE delivery across
  served and basement zones instead of requiring each zone to match its
  full output, so a valid basement split no longer ends the run. A
  mismatched unit total still fails, and errors cannot cancel across
  units. Ten golden manifests are re-captured; the movements
  and the two bitwise-identical manifests are recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Added: the DC-coupled hybrid battery surface. `Battery(dc_pv=...,
  inverter_ac_limit_w=..., dc_dc_efficiency=..., grid_forming=...,
  bms_mode=..., grid_export_rule=...)` configures a DC-coupled PV array behind
  the battery's shared AC inverter. The nested `dc_pv` block carries only the
  DC-side array fields; an unknown or AC-only key fails at `Battery(...)`, as
  does a `dc_pv` without a positive `inverter_ac_limit_w`, or the two hybrid
  knobs on an AC-coupled battery. `Battery.dc_pv` returns a fresh copy each
  read, and `Battery.bms_mode` accepts a bare variant identifier (`"Manual"`)
  or a typed mode object and returns the spelling it was built from. A
  dynamically added or replaced hybrid preflights and registers its array's
  front and (for `opposite_surface` bifacial) rear irradiance surfaces through
  `add_battery` / `replace_equipment`, and the roster change releases them.
  `GridServiceConfig(site_export_limit_w=...)` declares the whole premise's
  net active-power export ceiling (`0.0` is strict zero-export); a DC-coupled
  hybrid or a declared site limit runs the coordinated load-first pipeline.
  The configuration and physics are described in
  [docs/equipment/battery.md](docs/equipment/battery.md) and
  [docs/equipment/pv.md](docs/equipment/pv.md).

- Added: the `EvDriverMode` enum (`Auto`, `Manual`) with the
  `EvDriverMode.auto()` / `EvDriverMode.manual()` / `EvDriverMode.from_str`
  constructors, exported from `hares` and listed in `hares.__all__`, plus the
  keyword-only `driver_mode=...` on `EV(...)`, `EV.from_vehicle`,
  `EV.from_vehicle_with_archetype`, `EV.by_vehicle_id` and all 13 catalog
  shorthands, and the read-only `EV.driver_mode` property. `Auto` (the
  default; an omitted or `None` value resolves to it) keeps the built-in
  `EvDriver:<name>` actor, while `Manual` leaves the EV actorless so
  `Dwelling.add_ev` registers no driver and the caller owns every control
  signal. The single-writer ownership contract is documented in
  [docs/equipment/ev.md](docs/equipment/ev.md) and
  [docs/python.md](docs/python.md).

- Changed: checkpoint restore now fails closed when the checkpoint's actor
  roster does not match the target dwelling's registered actors in either
  direction (for example, restoring an `Auto`-EV checkpoint with a saved
  `EvDriver:<name>` state onto a `Manual`-EV dwelling), instead of silently
  dropping extra checkpointed actor states. Valid checkpoints with matching
  rosters remain wire-compatible without a schema bump.

- Added: class-level ZIP overrides on `ParsedDefaults`. Python exposes
  `ParsedDefaults(base, files=None, zip_class_overrides=None)`,
  `ParsedDefaults.with_zip_overrides(overrides)` and
  `ParsedDefaults.with_zip_for_class(class_name, **coefficients)`, along with
  the exported `ZipOverride` `TypedDict` (`zp`, `ip`, `pp`, `zq`, `iq`, `pq`,
  `pf`, `v0`, all optional). Overridden class rows compose onto packaged
  defaults, validate the ZIP closure invariants, propagate to every HPXML- and
  Python-constructed equipment instance of that class, and participate in the
  defaults provenance digest.

- Added: dedicated branch-circuit configuration on `ElectricResistanceWH`.
  `ElectricResistanceWH` takes an optional `branch_circuit` keyword and
  exposes a read-only `branch_circuit` property, paired with the exported
  `BranchCircuit` `TypedDict` (`breaker_a`, optional `voltage_v`,
  `phase_count` and `continuous_derate`). Branch circuits are validated
  against the dwelling's resolved `ElectricalService` (accepting either
  line-to-neutral or line-to-line single-phase voltages on three-phase wye
  services when `voltage_v` is declared) and govern simultaneous-element
  adequacy checks.

- Added: per-equipment secondary motor power-factor overrides on the eight
  applicable HVAC classes (`AirConditioner`, `RoomAC`, `ASHPHeater`,
  `ASHPCooler`, `MSHPCooler`, `MSHPHeater`, `ElectricBoiler` and
  `ElectricFurnace`). Each constructor accepts a keyword-only `secondary_pf`
  argument and exposes a read-only `secondary_pf` property, paired with the
  exported `SecondaryMotorPf` `TypedDict` (`fan`, `pump`). Invalid keys,
  out-of-range power factors, or components absent from the equipment class
  raise `ValueError`.

- Added: service-aware PV interconnection sizing. `hares.size_pv_system`
  and `Dwelling.estimate_pv_capacity` take an optional keyword-only
  `service` (a preset name or explicit `ElectricalService` table); the
  dwelling defaults it to its resolved grid service. The service's busbar
  rule selects the backfeed limit (`Nec120PercentOppositeEnds`,
  `ServiceRated` as `min(busbar, main)`, or `IecLoadSideSummation` as
  `busbar - main`, failing closed when a required rating is absent), and
  the service's unity-power-factor voltage converts the limit to AC power
  (240 V split phase, 230 V single phase, `sqrt(3) * 400 V` balanced
  three-phase wye). The new
  `hares.required_service_ampacity(service, target_ac_w=..., standard=...)`
  returns the smallest rating in the `nec_residential` or `iec60898_1`
  series that carries a target AC output, raising `ValueError` when the
  target exceeds the series. Declaring an explicit service ampacity
  alongside `main_panel_ampacity` or `main_breaker_ampacity` fails closed.

- Changed: the PV interconnection backfeed limit applies the NEC 2023
  Art. 705.12(B)(2) 125% inverter continuous-output factor. The continuous
  backfeed current is now `(1.20 * busbar - main_breaker) / 1.25`, so a
  100 A busbar with a 100 A main breaker permits 16 A (3840 W AC) rather
  than 20 A (4800 W AC), and the reverse helper
  `required_main_panel_ampacity` and `required_service_ampacity` now
  require `(1.25 * I + main) / 1.20`. `hares.required_main_panel_ampacity`
  also validates `target_ac_w` fail-closed and raises `ValueError` for
  non-finite or non-positive values.

- Added: the optional residential electrical service on the declared grid
  service. `[simulation.grid].service` (Rust
  `GridServiceConfig::service: Option<ElectricalService>`) accepts one of the
  four presets (`north_america_split_phase`, `north_america_three_phase_208v`,
  `iec_single_phase_230v`, `iec_three_phase_400v`) or an explicit table of
  `phase`, `line_to_neutral_v`, `line_to_line_v`, `standard`,
  `busbar_rule`, `main_breaker_a` and `busbar_rating_a`; an undeclared
  service resolves to `north_america_split_phase` through
  `GridServiceConfig::resolved_service`, and an undeclared service still
  serialises without a `service` key. The `ElectricalService`,
  `ServicePhase`, `ElectricalStandard`, `BusbarRule` and `AmpacityStandard`
  domain types live in `hares-types` and are re-exported from `hares-physics`
  and `hares-input`. Python exposes the `GridServiceConfig(service=...)`
  keyword and read-only `service` property, plus the exported
  `ElectricalService` `TypedDict` and its `ElectricalServiceName`,
  `ServicePhaseName`, `ElectricalStandardName` and `BusbarRuleName` literals;
  an unknown preset name, an unknown table key or an out-of-contract service
  raises `ValueError`. `Dwelling` now hands each equipment item the resolved
  service through `Equipment::set_electrical_service` immediately before its
  `init`, without touching the shared grid state.

- Changed: natural ventilation is solved as a single-zone per-facade
  AirflowNetwork instead of the legacy scalar wind-and-stack estimate.
  Every operable window becomes an aperture with a Swami & Chandra (1988)
  surface-averaged wind-pressure coefficient keyed on the facade's gross
  side ratio, an EnergyPlus `SimpleOpening` buoyancy-plus-wind exchange
  solved to a 1e-12 kg/s mass balance, and a Warren & Parkins (1985)
  10 m-reference single-sided floor combined by `max`; the open area is
  `window_area * fraction_operable * 0.5 * 0.2` (the double-applied 0.67
  is gone) and the aperture height is the parsed overhang distance or the
  OpenStudio-HPXML 4 ft default. The `observe`-only natural-ventilation
  frame columns change with it: `Natural Ventilation Cw (-)` and
  `Natural Ventilation Wind Angle (deg)` are removed in favor of
  `Natural Ventilation AFN Flow (m3/s)`,
  `Natural Ventilation Single-Sided Floor (m3/s)`,
  `Natural Ventilation Floor Active (bool)`,
  `Natural Ventilation Zone Pressure (Pa)`,
  `Natural Ventilation Mass Residual (kg/s)` and
  `Natural Ventilation Iterations (count)`. Ten golden manifests are
  re-captured; the movements and the two bitwise-identical winter
  manifests are recorded in the numeric log under
  [docs/python.md](docs/python.md).

- Added: the resolved AFN natural-ventilation read-back on
  `Dwelling.resolved_model()`, under the `natural_ventilation` key: the
  terrain class, the runtime `open_fraction`, `t_base_c`,
  `max_outdoor_humidity_ratio` and `max_ach`, and per aperture its
  azimuth, openable area, height and height source (`overhang` or
  `default`), sill elevation, side ratio and side-ratio source
  (`gross_wall_area` or `fallback`), and discharge coefficient, or `None`
  when the dwelling has no operable windows. The Python types are the
  `ResolvedNaturalVentilationDict` and `ResolvedOpeningDict` TypedDicts.

- Changed: post-autosize HVAC and water-heater typed-config rebuilds validate
  the original `zone_id` before converting it to `u16`. An out-of-range value
  no longer wraps to a different valid zone, and a wrong type no longer reads
  as an absent zone. Typed initialization and override merging accept an
  integral JSON float such as `1.0` as the same zone as integer `1`, matching
  the shared zone parser instead of rejecting it at the concrete serde schema.

- Changed: `BmsMode.time_of_use_optimization` applies its
  `charge_threshold_percentile` and `discharge_threshold_percentile` on the
  published `[0, 100]` scale instead of passing them unconverted into the
  Rust field's `[0, 1]` fraction: both percentiles previously selected the
  day's maximum price at the published `25.0`/`75.0` defaults, so the charge
  and discharge thresholds coincided. The Python defaults (`25.0`, `75.0`),
  the `[0, 100]` scale and the `__repr__` read-back are unchanged. Every
  fallible `BmsMode` factory now validates the whole mode (finite `[0, 1]`
  SoC fractions, non-negative deadbands, positive `min_duration_steps`,
  finite non-negative storm wind thresholds and nested base modes) and raises
  `ValueError` for an invalid value, and `time_of_use_optimization` rejects a
  charge percentile above the discharge percentile. `python/hares/_hares.pyi`
  gains the previously missing
  `price_deadband`, `min_duration_steps`, `soc_deadband`,
  `dr_deactivation_multiplier` and `wind_speed_deactivation_threshold_m_s`
  parameters.

- Changed: equipment zone-id parsing fails closed across typed `zone_id` and
  nested `duct.duct_zone_id`/`ducts.duct_zone_id` fields as well as raw
  `zone_id`, `duct_zone_id` and `basement_zone_id` keys. A present but
  malformed zone id (zero, negative, fractional, out of range, non-finite, or
  a wrong type such as a string, boolean or array) now raises an equipment
  error naming the key, received value and equipment instead of reading as
  absent and falling back to the conditioned zone; an absent key or an
  explicit `null` keeps the existing fallback, and a valid `1..=65535` zone
  id resolves unchanged (including routing typed AC and heat-pump-heater duct
  losses to the configured nested `duct.duct_zone_id`).

- Changed: HPXML numeric parsing and the post-autosize typed-config rebuild
  fail closed. A present but empty, non-numeric or non-finite numeric HPXML
  element now raises a parse error naming the element and raw text, with
  parent and system context for child-element reads, instead of silently
  reading as absent and applying a default across the envelope, load, DER,
  pool, HVAC and water-heater
  resolvers; an absent element keeps its existing default. The autosize
  rebuild helpers reject a malformed `number_of_speeds`,
  `{prefix}_setpoint_source` or `fuel_type` parameter with an error naming
  the equipment, key, received value and cause, while an absent or explicit
  `null` keeps the documented default; the serde `FuelType::WoodPellet`
  round-trip spellings (`woodpellet`, `wood_pellet`, `wood pellet`) resolve
  to wood pellet.

- Changed: configuration deserialization fails closed at the parse boundary.
  The internally tagged `ScheduleSourceConfig`, `HandlerConfig`, `ConfigPayload`
  and `SetpointSource` enums now reject an unrecognised key instead of
  silently dropping it. `DistributionKind` validates its parameters (finite,
  positive, ordered) when it is parsed and again before each stochastic draw,
  so a NaN, infinity, non-positive `lambda`, negative `std_dev` or inverted
  range cannot reach sampling. A malformed `{prefix}_setpoint_source` payload
  fails HVAC initialisation naming the equipment, key, received value and
  serde error instead of silently falling back to no schedule; an absent key
  or an explicit `null` still means no source.

- Added: the optional keyword-only `PV(iam=..., inverter_model=...,
  export_limit_w=..., bifacial=...)` options with the matching read-only
  `PV.iam`, `PV.inverter_model`, `PV.export_limit_w` and `PV.bifacial`
  properties. `iam` selects an optical incidence-angle modifier (`none`,
  `martin_ruiz`, `physical`, `tabulated`); `inverter_model` selects a
  part-load conversion curve (`sandia`, `tabulated`) resolved against
  `inverter_capacity_w`; `export_limit_w` caps device-terminal AC export; and
  `bifacial` selects a rear-irradiance model (`none`, `opposite_surface`,
  `ground_view_factor`). Each option is validated immediately at `PV(...)`:
  an unknown key, an out-of-range value, or an `inverter_model` without
  `inverter_capacity_w` raises `ValueError`, and the dict getters return a
  fresh copy so mutating one cannot change the equipment. A dynamically added
  or replaced `opposite_surface` panel registers and preflights its
  opposite-facing rear irradiance surface through `add_pv` /
  `replace_equipment`, and the roster change releases it. The `iam_factor`
  and `rear_irradiance_w_m2` equipment telemetry are published only when the
  corresponding model is active, and `inverter_efficiency` reports the
  realised AC/DC ratio when a part-load model is active. The models and their
  invariants are described in
  [docs/equipment/pv.md](docs/equipment/pv.md) and
  [docs/PHYSICS_DECISIONS.md](docs/PHYSICS_DECISIONS.md).

- Added: `SimulationConfig::strict_envelope_lut` (Rust, default `false`),
  exposed in Python as the `SimulationConfig(strict_envelope_lut=...)`
  keyword and property, and the `ResolvedBoundary.lut` read-back, exposed as
  the typed `"lut"` key on `Dwelling.resolved_model()` and
  `DwellingBlueprint.validate()` boundaries (`ResolvedLutDict`). An envelope
  construction-table lookup that cannot select a construction now reports a
  structured `envelope` warning in the run record instead of relaxing
  silently. Under
  `strict_envelope_lut = true`, an unmatched filter, an ambiguous candidate
  set, an unknown or unresolved name, or a minimal-R clamp that would discard
  matched filters fails the build naming the HPXML boundary; the selected row's full
  provenance (row identity, selection rule, per-filter outcome) reaches
  `ResolvedBoundary.lut`, and fenestration bypasses the table. The recorded
  `csv_line` is the row's true 1-based physical line. Two fleet goldens
  re-captured for the warning-driven home status and the corrected line
  numbers, recorded in the numeric log under [docs/python.md](docs/python.md).

- Added: `ActionPlan` and `batch_step_with_plan` on `hares._hares`
  (re-exported from `hares`). `ActionPlan` freezes an action layout
  (`action_layout`, `signal_type_by_equipment`, `action_bounds`), validating
  duplicate and case-variant duplicate fields, removed action keys, unknown
  signal types, a `deadband_c` column with no setpoint, and malformed bounds
  once at construction; `batch_step_with_plan` provides the precompiled
  action-plan path, stepping every environment detached with two lock
  acquisitions per environment (a read-only validation pass, then one
  execution lock per environment on the Rayon pool) and deterministic target
  order. Precompiling the plan eliminates per-step Python action-layout and
  bounds marshaling and plan compilation, reducing calling-thread allocations
  2-3x on eligible batches, while total wall-clock latency remains governed
  by Rayon step execution on small single-column layouts. It raises
  `ValueError` for duplicate dwelling handles or a dwelling whose
  `health_policy` sets `max_clamped_actions`; callers must guarantee no
  concurrent dwelling mutation for the call's duration. Legacy `batch_step`
  is the compatibility path outside those preconditions, keeps its exact
  signature, and now compiles its action layout via `ActionPlan` so targets
  dispatch in sorted (deterministic) order. Because of that compilation,
  legacy `batch_step` now rejects case-variant duplicate fields (for example
  `heat_c` and `HEAT_C` on the same equipment) and validates malformed
  layouts even when `actions=None`.

- Changed: `VecDwellingGymEnv.step` dispatches every eligible step through
  `batch_step_with_plan` (the plan compiled once in the constructor) instead
  of legacy `batch_step`: unique dwelling handles, no dwelling configuring
  `health_policy.max_clamped_actions`, and no other thread mutating a
  dwelling for the step's duration are the preconditions, and a stepping
  dwelling's results are unchanged on all three paths (the precompiled
  action-plan path, legacy `batch_step`, the pure-Python fallback).

- Changed: `VecDwellingGymEnv.step` on the pure-Python fallback (a caller
  forcing the module's `rust_batch_step` to `None`) reports a failed step
  or a failed observation read, of either engine failure family (a
  `RuntimeError` or a `ValueError` class), as that environment's terminated row
  (`info["error"]`, `info["error_msg"]`, `info["observation_error"]` and,
  for a poisoned dwelling, `info["dwelling_fatal"]`, with the last
  observation kept on a step failure and NaNs on an observation failure)
  instead of raising out of `step()`: the row contract the two native
  paths already published.

- Changed: `clip_action` with an empty action and layout is a true no-op:
  it no longer records external input or by itself makes the finished run
  non-replayable. This keeps no-action single and vector gym steps aligned
  with both native batch entrypoints.

- Changed: an extreme negative HPXML site UTC offset is refused as an input
  error instead of overflowing the offset-range check and panicking.

- Removed: the `hares_core::environment::SurfaceIrradianceTable` type,
  `EnvironmentManager::shared_surface_irradiance()`, and the unused
  `hares_input::forcing::ForcingRow::solar_zenith_deg` field from the Rust
  API. Each step's per-surface irradiance is now computed on the fly from an
  internal per-manager projection plan, so the annual per-surface table, its
  process-global cache and its content key are gone; callers that need the
  solar zenith angle derive it from `ForcingRow::solar_altitude_deg` via
  `(90.0 - solar_altitude_deg).max(0.0)`. Published irradiance is unchanged.

- Added: native ISO 16358-1:2013 `CSPF` cooling support on HPXML
  `AnnualCoolingEfficiency` elements (rejected on heating and backup
  channels). Fixed-speed air-cooled units convert analytically via Clause
  6.4 (`COP_35 = CSPF / alpha`, `alpha = 1.0619019842759088`) and carry
  the ISO cyclic degradation coefficient (`plf_cd = 0.25`) without
  altering the startup ramp; multi-speed `CSPF` resolves native custom
  CSV rows first, applies the scoped Park et al. (2020) Table B1
  alternative linear bridge within the Table 4 market envelope for
  4-speed ductless mini-splits with one consolidated warning, and fails
  closed for unsupported configurations (including fixed-speed ground- and
  water-source heat pumps).

- Changed: multi-speed HVAC parameter resolution (`DefaultsStore::resolve_hvac_multispeed`)
  replaces discrete nearest-row lookup with strict kind-isolated
  continuous piecewise-linear COP/SHR interpolation, warned proportional
  boundary extrapolation with physical clamps, and downsample-only
  cross-speed selection preserving the source top capacity ratio (`1.2`
  on shipped MSHP rows). Declared 1-speed and 2-speed mini-splits now
  wire end to end as genuine `SingleSpeed` and `TwoSpeedSetpoint` /
  `TwoSpeedTime` equipment with matched curve fallbacks while omitted
  `<CompressorType>` retains the 4-speed variable-speed default, and
  `EER2` to `EER` conversion aligns with ANSI/RESNET/ICC 301-2022
  Addendum C-2024 Table 4.4.4.1(1) (`0.95` ducted, `1.00` ductless).

- Added: `PV` accepts `inverter_capacity_w` (the inverter's AC rating in W)
  and a typed `shading` dict, and exposes both as read-only properties. The
  shading dict is validated at construction, so an unknown shading key or `model`
  or an out-of-range parameter raises `ValueError`. `horizon` `points` accept
  Python `tuple` pairs as well as lists. Geometric shading
  (`obstruction`, `horizon`) blocks the direct beam while still admitting
  sky-diffuse and ground-reflected irradiance, and the capacity-weighted
  `shading_factor` telemetry reports the applied fraction.

- Changed: `hares.size_pv_system` and `Dwelling.estimate_pv_capacity`
  default `min_w` to `0.0`, so sub-2,000 W microinverter and balcony systems
  are sized directly; a roof that fits zero panels now fails instead of
  returning a zero-panel result. Whole-panel rounding respects `max_w` as a
  hard ceiling, so a `[min_w, max_w]` window containing no whole-panel
  multiple fails. Inverter or electrical limits that make the
  requested `min_w` unattainable also fail instead of returning a smaller system.
  Non-finite or non-positive `inverter_ac_w` and `max_dc_ac_ratio` values are
  rejected instead of being silently ignored.

- Changed: a PV system's DC-to-AC ratio (its total array capacity over
  `inverter_capacity_w`) is accepted in `[0.25, 2.5]` instead of `[0.8, 2.0]`,
  covering AC-oversized microinverter starter arrays and DIN VDE V
  0126-95:2025-12 plug-in solar systems; a ratio outside that window still
  fails the build, and a ratio inside it but outside the typical band
  `[0.8, 2.0]` now reports one warning through `Dwelling.take_warnings()`
  instead of a log line only.

- Changed: an explicitly timestamped schedule CSV (a `timestamp` or `time`
  column, either explicit origin) addresses its rows by the elapsed seconds from
  its own first timestamp instead of counting from Jan 1, so a mid-year
  file reads its row 0 at the run's first step, and a table that cannot
  cover the run's span surfaces one `schedule` coverage warning (the
  checked span widens to the 24-hour warm-up day on sub-day runs with
  warm-up enabled). Downsampling such a table rejects an incomplete
  trailing group fail-closed instead of discarding it: the source row
  count must be divisible by the downsampling factor. Index-only CSVs
  keep the annual calendar addressing, and no committed golden manifest
  changes: every golden uses an index-only schedule.

- Changed: the envelope's same-zone (party and interior) boundaries
  resolve as one EnergyPlus `Adiabatic` zero-flux fin: the layer stack is
  cut at the plane where the kept capacitance equals the surface's exact
  inside-face effective capacitance, and each kept layer subdivides by
  the ISO 13786 diurnal rule. The resolved model's `r_effective_m2k_w`
  reads that physical fin series plus the interior film for same-zone and
  exterior-facing boundaries alike. A `<Door>` or `<Window>` attached to
  a same-zone adiabatic party wall is now skipped before area
  subtraction, so the parent wall keeps its gross area. Run results move
  (the interior-mass coupling and the zone temperatures shift); every
  committed golden was re-captured and the numeric log is in
  [docs/python.md](docs/python.md) under "Numeric changes".

- Added: `CalibrationDwelling` and `CalibrationRun`, the immutable
  calibration evaluation surface. `CalibrationDwelling.from_dwelling(dwelling)`
  wraps a dwelling's configuration; each `evaluate(overrides,
  observation_fields, periods, seed)` call builds a fresh immutable
  dwelling blueprint with the call's overrides and seed, freezes ONE
  observation plan, runs the requested independent `(start,
  duration_seconds)` periods and returns a `CalibrationRun`: the
  observations of every period as one Arrow table (`ipc_bytes()` serialises
  the stream, `arrow()` exposes it zero-copy), the fields and their units,
  the timestamp convention, the seed, the periods' warm-up outcomes and the
  provenance carried in the schema's metadata, and the periods' warm-up
  outcomes readable with `warmup_residuals()`. The surface's honesty: the
  source dwelling is never acquired and its state cannot move (a
  successful evaluation leaves the source's checkpoint and health bitwise
  unchanged); an unknown override or observation field fails with 0 run
  steps simulated (the plan freezes against a no-warm-up build, before any
  build that simulates), every failure the engine's own typed exception
  class carrying the failing `stage` and the `steps_simulated` as
  attributes; an evaluate with zero periods is refused, never substituted
  with empty output; there is no in-place parameter application and no
  hidden parallel run pool (the periods run sequentially on the calling
  thread, one dwelling resident at a time); the same seed, overrides and
  periods reproduce byte-identical IPC.

- Added: the `max_memory_rows` keyword on `SimulationConfig` (default
  `None`): the memory reports' soft row cap. A `Memory`-destination
  report whose run projects more rows than the cap fails validation
  naming the report, the projection and the remediation (stream the
  report to a `Parquet` or `Csv` destination, attach a callback, or
  raise the cap); the setter re-runs the same check, so a config object
  stays valid after every successful mutation. Unset,
  no run's behavior changes.

- Added: the `Fleet.simulate` path's Rayon pool is cached per thread
  count: the first call with a given `n_threads` builds the pool and
  every later call with the same count reuses it, instead of a fresh
  pool per call. `n_threads=0` keeps the global Rayon pool.

- Added: the `der_1547` keyword on the `PV`, `Battery` and `EV`
  constructors: the inverter's IEEE 1547-2018 response surface, a dict
  with `category` ("I", "II" or "III") selecting the standard's default
  abnormal-condition settings and an optional `overrides` dict
  parameterizing the trip tables, the frequency-droop function and the
  enter-service criteria. The `overrides` dict carries the profile's
  `nominal_freq_hz` (default 60 Hz): a non-60 Hz nominal requires every
  frequency threshold and enter-service bound explicitly, and the
  resolved profile must match the service declared on
  `SimulationConfig.grid`, so a 60 Hz profile cannot attach to a 50 Hz
  service. Absent (the default) leaves the layer unconfigured: the
  pre-1547 behavior with the run's first grid excursion warned and every
  excursion counted, watched on the declared 50 or 60 Hz service's
  continuous-operation band. The per-DER trip state (0.0 online, 1.0 tripped) reads on
  the telemetry surface's `equipment()` dict under `der1547_tripped`,
  aligned with `names`.

- Added: the `grid_code` key in the `der_1547` dict on the `PV`, `Battery`
  and `EV` constructors: a named grid-code profile (`ieee_1547_cat_i`,
  `ieee_1547_cat_ii`, `ieee_1547_cat_iii`, `en_50549_1`,
  `as_nzs_4777_2_2020_a2_region_a`, `iec_61727`) or `custom`, mutually
  exclusive with the legacy `category`. EN 50549-1 has no built-in
  interface protection and requires all sixteen DSO-delegated fields;
  `custom` requires all twenty-six core fields; IEC 61727 is PV-only and
  rejects the frequency-Watt overrides; a named profile pins its nominal
  frequency and rejects `overrides.nominal_freq_hz`. The `overrides` dict
  gains `fw_of_ref` (`rated_power` or `frozen_power`). The single-stage
  50 Hz profiles report the stage-1 trip label (`UF1`/`OF1`), and an
  unconfigured DER on a 50 Hz service watches `[0.85, 1.10] pu` and
  `[49.0, 51.0] Hz`. The runtime `Der1547Settings`, `Der1547Overrides`,
  `GridCodeName`, `Der1547CategoryName` and `DroopPowerReferenceName`
  types are exported from `hares`.

- Added: `EnergyClosureReport` (with `system`, `zones`,
  `residual_ppm_of_gross`), `ClosureRow` (with `stored_delta_wh`,
  `delivered_end_use_wh`, `tolerance_gross_wh`, `residual_wh`,
  `residual_ppm_of_gross`) and
  `ZoneClosureRow` (with `zone`, `delivered_end_use_wh`,
  `zone_air_stored_wh`): the run's energy-closure report, exposed at
  `RunResult.health.energy_closure`. The report integrates the per-step
  thermal balance the `thermal_balance` invariant enforces over the run's
  production steps (warm-up excluded), so the residual the per-step
  tolerance `max(1 W, 1e-6·gross)` admits silently becomes a visible run
  total. The row carries no gains or conduction column: the solver's two
  remaining terms are the step map's affine decomposition against a 0 C
  boundary reference, not physical quantities.

- Changed: the battery override's `bms_mode` and `grid_export_rule`
  accept the spellings a config naturally writes: a bare variant
  identifier (`"Manual"`, `"Disabled"`), the legacy double-encoded JSON
  text (`'"Manual"'`), a typed mode object serialised to a string, or
  the typed object itself (`{"SelfConsumption": {...}}`), which
  previously failed the build. Numbers, booleans, arrays, unknown
  variants and domain-invalid mode parameters fail the build naming the
  field and the battery. The missing-control diagnostic for an HPXML
  battery names the routes that work: the override's `bms_mode` or a
  `BatteryManagement` actor joined after the dwelling is built.

- Changed: the `Battery`, `PV` and `EV` constructors take the SI names,
  keyword-only: `Battery(name, *, capacity_j, max_charge_w=None,
  max_discharge_w=None, ..., inverter_capacity_va=None, ...)`,
  `PV(name, *, capacity_w, tilt, azimuth, sam_lut_path=None,
  soiling=None)` and `EV(name, *, capacity_j=None,
  max_charging_power_w=None, ..., charger_capacity_va=None, ...)`; the
  `BmsMode.self_consumption` and `ChargingStrategy.solar_surplus` /
  `.v2g` payloads take `surplus_deadband_w`, `min_charge_rate_w` and
  `max_export_w`, keyword-only. A removed keyword names its replacement;
  the parent's positional forms raise `TypeError`.

- Changed: `batch_step` takes the actions as a C-contiguous
  `(n_envs, n_actions)` float64 buffer protocol view (a numpy array among
  them), read in place, one row per dwelling, or `None` for no actions
  (the old `list[list[float]]` form is gone), and gains the
  `include_step_dict=False` keyword: the row's `"step"` dict, the same
  dict `Dwelling.step()` returns, is built only when asked, and the row's
  zone keys are cached per dwelling instead of rebuilt per step.
  A multi-dimensional buffer whose declared shape is not
  `(n_envs, n_actions)` raises `ValueError` naming the expected and the
  received shape (a wrong-shaped buffer was accepted and read in flat
  order, landing its floats on the wrong dwellings); a 1-D buffer of the
  exact item count is the flat form.
  `info["warning_count"]` is an int (was a float), and the single-dwelling
  gym's step info omits `"seed"` when no seed is set (was `0`) and builds
  no telemetry dicts under the default reward.

- Changed: `batch_step` classes a step failure's fatality from the
  dwelling's own state (the flag crossing the batch boundary as data), not
  from the error message's text: a transient failure whose message merely
  carries the fatal sentinel's wording is no longer reported under
  `info["dwelling_fatal"]`, and a panic that poisons the dwelling's lock
  now is. The messages themselves are unchanged.

- Added: `defaults_dir()`: the packaged defaults directory, the
  `defaults` tree the installed package carries, resolved from the
  installed package's own location. `defaults=None` (the constructors'
  signature default) reads it: a dwelling built with no `defaults`
  keyword reads the packaged tree, an explicit `defaults` path
  overrides it, and nothing depends on the working directory. A missing
  or unreadable defaults tree at whatever path resolves is a
  construction error naming the file it missed. `ParsedDefaults`'s
  `base` is required, and the defaults loader's sub-tables (the HVAC
  multispeed CSV, the water-heating CSV, the envelope LUT's three CSVs)
  are required files: no warning degrades a store or a lookup any more.

- Added: `ReportSpec`, `Selection` (with `verbosity`, `named`, `pattern`,
  `diagnostics`), `Frequency` (with `timestep`), `Destination` (with
  `memory`, `parquet`, `csv`, `callback`), `RunResult`, `ReportResult`,
  `RunMetrics`, `RunHealth`, `WarmupOutcome`, `WarmupResiduals`, `Warning`,
  `Provenance`, `EquipmentProvenance`, `SiteLocationOverride`.
- Added: `HealthPolicy` (with `strict()`), `HaresHealthPolicyError`, and
  the `SimulationConfig.health_policy` keyword.
- Added: `WarmupConfig` (the EnergyPlus warm-up criteria over the Rust
  table's defaults) and the `SimulationConfig.warmup` keyword: an omitted
  `warmup` converges with the Rust defaults, `warmup=None` disables, a
  `WarmupConfig` sets the criteria; the removed `initialization_duration`
  keyword names `SimulationConfig.warmup`.
- Added: `SimulationConfig.scenario_seed` (the run's scenario seed, mixed
  into every per-dwelling stream key), `SimulationConfig.schedule_diversity`
  (`"on"` by default, `"off"` restoring the shared generated-profile
  columns) and `ScenarioSpec` (the declared scenario: the parameters'
  distributions, units, targets and correlation groups, with
  `sample(master_seed, scenario_id, bldg_id)` and the overrides form
  `sample_overrides` the dwelling constructor's `overrides=` accepts).
- Added: `Dwelling.finish()`, `Dwelling.health()`,
  `Dwelling.initialize()`, `Dwelling.attach_callback()`,
  `Dwelling.config()`, `Dwelling.dwelling_fatal`,
  `Dwelling.set_solar_override()` and the solar-override and LUT-injection
  methods, `DwellingBlueprint` and its constructors, `SimulationPlan`,
  `SimulationConfig.diagnostics`, `Fleet.from_resstock`,
  `SteppableFleet` and its methods.
- Added: `FleetReport` (a `Selection`, a `Frequency` and the fleet's
  `HealthPolicy`), `FleetResult` (with `aggregate`, `covered_weight`,
  `homes`, `coverage`, `n_succeeded`, `n_failed`,
  `peak_live_home_results`), `Coverage` (with `weight_total`,
  `weight_ok`, `weight_flagged`, `weight_failed`), and the
  `Frequency` constructors `minutes`, `hourly`, `daily`, `monthly`,
  `annual` and `run_period`.
- Added: `ReportResult.arrow()` and `FleetTable` (a fleet result's
  `aggregate`, `covered_weight` and `homes` are now `FleetTable`
  objects): each exports its table through the Arrow PyCapsule interface,
  `arrow()` returning the stream object every Arrow consumer (polars,
  pyarrow, pandas through pyarrow) imports zero-copy, the underlying
  buffers shared; `table()` reads it as the polars frame as before, and
  both take `rechunk: bool = True` (a report's batches concatenated once
  on the first rechunked export, then shared; a fleet table is one
  batch).
- Removed: `FleetResults` with `per_dwelling_metrics`,
  `aggregate_timeseries` and `failures`: read `FleetResult.homes` (a
  failed home is a `homes` row with status `failed` and its reason),
  `FleetResult.aggregate` and `FleetResult.n_failed`.
- Renamed: `AggregationResolution` (with the `resolution=` keyword) to
  the `FleetReport`'s `frequency` (`Frequency.minutes(15)` is the old
  `FifteenMin`, `Frequency.hourly` the old `Hourly`).
- Removed: `Dwelling.results()`: read the run's reports off the
  `RunResult` (`simulate()`'s or `finish()`'s return,
  `result.reports[i].table()`).
- Removed: `Dwelling.metrics()`: read `result.metrics` off the
  `RunResult`.
- Removed: `Dwelling.finalize_billing()`: `finish()` closes the final
  billing period; `billing_summaries()` reads the summaries after it.
- Removed: `Dwelling.set_tariff()`: use `set_electric_tariff()` (and
  `set_gas_tariff()`).
- Renamed: `SimulationMetrics` to `RunMetrics` (the same getters, read
  off the `RunResult`).
- Removed keywords: `write_output`, `output_format`, `output_path`,
  `output_verbosity`, `retain_batches`, `rotation` (pass
  `reports=[ReportSpec(...)]`); `latitude`, `longitude`, `elevation_m`,
  `utc_offset_h` (pass `site_location=SiteLocationOverride(...)`); the
  `time_res_s`/`duration_s` forms became `time_res`/`duration`.
- Moved to the shared `_hares_types` stub module (still exported, typed
  there once for both modules): `StepResult`, `FleetStepEntry`,
  `SteppableBuildError`, `SteppableStepResult`.
- Added module functions: `batch_step`, `field_bounds`,
  `field_bounds_table`, `clip_action` (the RL fast paths), and the
  weather parsers `parse_weather`, `parse_epw`, `parse_psm3`,
  `parse_tmy3`, `parse_resstock_csv`.
- Added: the equipment classes `ElectricBoiler`, `ElectricFurnace`,
  `GasBoiler`, `IndirectTank`, `TanklessWaterHeater`; the exceptions
  `HaresConfigError`, `HaresEquipmentError`, `HaresSimulationError`;
  the callback info class `BatchInfo` and the callback error class
  `HaresCallbackError` (a `HaresSimulationError` subclass; an exception
  from an attached callable is chained as its `__cause__`). The
  `Dwelling.attach_callback` callable receives each batch as the
  zero-copy Arrow batch (the Arrow PyCapsule array interface over the
  batch's own buffers), which every Arrow consumer imports directly.
- Added: `Alignment` (with `instant`, `local_clock`) and the
  `alignment=` keyword on `Fleet.from_buildings` and
  `Fleet.from_resstock`: the fleet's declared time alignment.
- Added: the `master_seed=None` keyword on `Fleet.from_resstock`: the
  fleet's master random seed, each home's event-load streams deriving
  from it and the home's own building id; `None` keeps the documented
  default seed of 0, and the build report names the seed the fleet runs
  under. The seed does not reach the DR compliance driver's draw, the
  EV driver's key material or a noisy TimeWindows source's keystream
  key: each keys on its own configured seed or identity, and the fleet
  path constructs none of them today. If the fleet path gains actor or
  noisy-source construction, the master seed must thread into their
  unspecified-seed derivations the same way.
- Added: `ObservationPlan`, `Dwelling.observation_plan(fields)` and
  `Dwelling.observe_into(plan, out)`: the frozen per-step observation
  layout the RL environments read through. The plan is built once per
  episode against a built dwelling (an unknown field fails there, naming
  it); every step fills a caller-owned buffer in place through its
  buffer protocol, allocation-free, the values and NaN handling
  `to_observation_vec` reports. `batch_step` takes the plans and the
  batch's own `(n_envs, n_fields)` buffer instead of the field list, and
  its rows no longer carry `obs`: the buffer is the observation.
- Added: `DwellingBlueprint.validate()` and
  `DwellingBlueprint.catalogue()`: the blueprint's assembly alone, with
  no warm-up and no step. `validate()` reads the resolved model back as
  a dict: `site` (each resolved field's value beside its `*_source`
  label), `clock` (`start` as the first step's local standard time,
  `utc_offset_s`, `time_res_s` and the simulated step count `steps`) and
  `boundaries` (each boundary's `id`, `kind`, `area_m2`,
  `r_effective_m2k_w`, `films_m2k_w`, `c_j_k` and its construction
  `layers`, outside to inside, each layer's `r_m2k_w` and `c_j_m2k`),
  `equipment` (each entry's `name`, `id`, `end_use` and typed
  `parameters`), `setpoints` (each side's active setpoint source) and
  `warnings` (the assembly's construction-time warnings, one
  `"{source}: {message}"` string each, as `take_warnings()` returns
  them).
  An infeasible input raises here with the same message `build()` fails
  with, and a fraction of its cost: the build's warm-up never runs.
  `catalogue()` returns the `Catalogue` the built dwelling's
  `catalogue()` returns, without building it. The blueprint is not
  consumed: `build()` still works after either call.
- Added: `Catalogue` and `Variable` (every variable's `name`, `unit`,
  `kind`, `aggregation`, `sampling`, `nullable`, `source`, `labels`,
  `across_homes` and `description` readable, the `digest()`, the
  iteration, `to_json()`/`from_json()`), `Dwelling.catalogue()` and
  `RunResult.catalogue`, and `metrics_from_table(table, catalogue,
  time_res, setpoint_deadband_c=None)`: any `__arrow_c_stream__`
  results table scored through the catalogue with the run's own
  accumulator (`time_res` in whole seconds; a reduced or non-Timestep
  table raises, naming the mismatch).
- Added: `BuildInfo` (the build's compile-time identity: `version`,
  `commit`, `dirty`, `profile`, `features`, `rustc`), `build_info()`
  (the extension build's own record), `hares.__version__` (the build
  identity's version, the pyproject version), and `Provenance.build` and
  `Provenance.catalogue_digest` (the catalogue digest as a 64 char hex
  string): every run's provenance now records what built it and the
  catalogue the run's reports are typed by.
- Added: `input_schema()`: the machine-readable schema of every input the
  engine reads, as a dict of its sections (`config_fields`,
  `dwelling_fields`, `settings_fields`, `override_classes`,
  `removed_keys`, `schedule_columns`, `unused_schedule_columns`,
  `defaults_files`, `hpxml_elements`, `rejected_hpxml_elements`), each
  field with its type, unit, default, bounds and description; every
  section derives from the engine's own typed definitions, so a consumer
  that classifies its fields reads the schema instead of HARES source.
- Added: `ParsedDefaults.read_files()`: the defaults files the load read,
  in load order (the read list the schema's `defaults_files` publishes);
  and the `ParsedWeather` header getters `latitude`, `longitude`,
  `elevation_m` and `timezone_offset_h` (the header's own values, the
  site resolution's fallbacks).
- Added: `resample_weather(weather, site, config)`: the engine's own
  per-step weather channels as a polars frame, one row per step of the
  configured horizon: the `Time` column and `Outdoor Dry Bulb (C)`,
  `Outdoor Humidity Ratio (kg/kg)`, `Outdoor Pressure (kPa)`,
  `Wind Speed (m/s)`, `Sky Temperature (C)`, `GHI (W/m2)`, `DNI (W/m2)`,
  `DHI (W/m2)`, `Temperature - Ground (C)` and `Hot Water Mains
  Temperature (C)`. The evaluation is the environment update's own, so
  the channels match the run's internal series bitwise. `weather` is a
  path, a `(text, format)` pair or a `ParsedWeather`; `site` is the
  resolved site dict (a missing coordinate a `KeyError` naming it);
  `config` the run's `SimulationConfig`. The wind direction is not one
  of the channels: a direction has no mean over a period, so it is not a
  catalogue variable.
- Added: `Provenance.inputs`: what the run read, recorded when each input
  was parsed. `None` for a synthetic TOML dwelling (that path reads the
  TOML, recorded nowhere in the records, and the absence discloses that);
  otherwise a dict with `hpxml`, `schedule` (`None` when the schedule is
  generated from the HPXML: its inputs are the config and the profiles
  CSV, both recorded) and `weather`, each a record of
  the file's `path` (or `kind` `"text"`/`"bytes"` for content) and its
  `sha256` as a 64 char hex digest over the bytes read; plus
  `weather_format` (the format the run parsed the weather as:
  `"epw"`, `"psm3"`, `"res_stock_csv"` or `"tmy3"`),
  `defaults_files_sha256` (the digest over every defaults file the load
  read, in load order, the schedule profiles file composed last) and
  `defaults_replacements`.
- Added: `OutputVariable` and the `Actor` methods `output_variables()`
  and `set_output()`: a Python actor declares its output variables (name,
  unit, kind, aggregation, across homes, sampling, labels, description)
  and publishes their per-step values during `decide()`; the declared
  variables enter the output catalogue as `actor:<name>:<var>` columns.
  A publication made outside `decide()` lands at the next drain (the
  next `decide()`'s return); one made after the last drain is dropped.
- Added: the parsed-input handles `ParsedHpxml`, `ParsedWeather` (with
  `from_path(path)` and `from_text(text)`; `ParsedWeather` also taking
  `format=` for content, the format a path detects), `ParsedSchedule`
  (with `from_path(path)` and `from_text(text)`, each taking
  `weather_meta=`: the parsed weather whose meta a schedule's
  offset-less timestamps resolve against, the same fallback the config
  path passes) and `ParsedDefaults`
  (`ParsedDefaults(base, files=None)`, the per-file replacements a
  relative-path to content dict, and `with_file(relative_path,
  content)`): parse once, build many dwellings. `Dwelling.from_hpxml`,
  `DwellingBlueprint.from_hpxml` and the `DwellingConfig` constructor
  accept a handle anywhere they accept a path, and share it
  (construction from a handle reads no file); construction still
  releases the GIL. `Dwelling.blueprint()` reads the frozen blueprint
  the dwelling was built from (`DwellingBlueprintRef`, whose
  `parsed_inputs()` is the `ParsedInputs` record holding the handles'
  shared `Arc`s).
- Added: `Dwelling.resolved_model()`: the resolved-parameter read-back,
  the parameters the physics actually uses, computed at assembly after
  defaults, autosizing and overrides and before warm-up and never
  rebuilt afterwards. A dict of SI floats and strings: `equipment`
  (each entry's `name`, `id`, `end_use`, `parameters` as
  `name`/`value`/`unit` dicts and the active `heating_setpoint` and
  `cooling_setpoint` provenance labels), `boundaries` (the RC network's
  `r_effective_m2k_w`, `films_m2k_w`, `c_j_k` and the layers'
  `r_m2k_w`/`c_j_m2k`), `windows` (the resolved effective `u_w_m2k` and
  `shgc`), `infiltration` (`ach50`, `ela_m2`, `constant_ach`), `site`,
  `clock` (the first step's local wall clock, the site offset, the step
  and the simulated step count) and `warnings` (the assembly's
  construction-time warnings, one `"{source}: {message}"` string each,
  as `take_warnings()` returns them).
- Added: `RunResult.export_replay(dir)`, `replay(dir, defaults=None)`
  and `Provenance.tariff`: the replay export. `export_replay` writes the
  run's resolved configuration, inputs, seeds and build identity into
  `dir` (`replay.toml`, `overrides.json` when the run carried overrides,
  `tariff.json` when it attached a tariff, and the inputs' content);
  `hares.replay(dir, defaults=...)` loads it, builds the dwelling and
  simulates, returning the replayed run's `RunResult`, its frames
  bitwise the original's (`defaults=None` reads the packaged defaults). A
  run whose dwelling was changed in a way a
  replay cannot rebuild (an edited blueprint, equipment or LUT changes,
  a caller-registered actor, caller-supplied control inputs, a restored
  state) fails the export with `HaresConfigError` naming every such
  category, nothing written. `Provenance.tariff` reads the attached
  tariff as a dict holding `tariff` (the tariff's own dict) and `zone`
  (the IANA name), or `None`.
- Added: `ScenarioSample` (with `master_seed`, `scenario_id`, `bldg_id`
  and `overrides()`), `ScenarioSpec.sample_record(master_seed, scenario_id,
  bldg_id)` and the `scenario_sample=` keyword on `Dwelling.from_hpxml`:
  the scenario pairing handle. A sample's draw key is the
  `(master_seed, scenario_id, bldg_id)` triple; the constructor refuses
  a build whose `SimulationConfig.scenario_seed`, `master_seed` or
  `bldg_id` differs from the handle's, naming both values before any
  home runs. A matched handle applies its sampled overrides (the
  caller's own `overrides=` entries win per key). The free-standing
  `sample` and `sample_overrides` forms remain unchecked, the
  documented default for a study that does not bind the handle.
- Added: the stub's member lines for the members the binding publishes:
  the pickling state `state_json()` on `Selection`, `Frequency`,
  `Destination` and `ReportSpec` (each configuration object's own serde
  JSON, so it crosses a process boundary as data),
  `StormWatchTrigger`'s `is_manual`, `wind_speed_threshold_m_s` and
  `wind_speed_deactivation_threshold_m_s` reads,
  `Battery.tesla_pw2_nca()`, the `TariffBuilder` setters
  `set_export_hourly_schedule()` and
  `set_minimum_charge_excludes_export()`, the `GridExportRule`
  constructors `solar_only()`, `unrestricted()`, `disabled()` and
  `from_str()`, `Mode.On` with its `on()` factory, and the `EndUse`
  variants `COOKING`, `LAUNDRY`, `DISHWASHER`, `POOL_PUMP`,
  `POOL_HEATER`, `SPA_PUMP`, `SPA_HEATER` and `CEILING_FAN`. The stub is
  the static type contract: a member the binding publishes without the
  stub line is a pyright error for typed callers.
- Changed: the Rust `hares-envelope` `StateSpaceModel` exposes its output
  matrices through read-only `c()` and `d()` accessors instead of public
  `c`/`d` fields, so the construction-time output classification cannot be
  invalidated after construction. `output_into` uses a guarded fast path when
  `C` is exactly one-hot and `D` is exactly zero, bitwise identical to the
  dense `C·x + D·u` output including signed zero and falling back to the dense
  products for non-finite inputs.
- Changed: the Rust `hares-output` `MetricsCalculator` folds end uses through
  lexicographically sorted dense slots instead of per-step `BTreeMap` lookups,
  and a checkpoint's metrics section is validated by one fail-closed
  `validate_snapshot` (called by both `apply_snapshot` and the dwelling's
  restore gate) before any state changes. The superseded `plan_snapshot`,
  `time_res_secs` and `rolling_peak_ring_len` accessors are removed; the
  `MetricsAccumulatorsSnapshot` checkpoint wire format is unchanged.
