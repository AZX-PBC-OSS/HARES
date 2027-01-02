# Invariants & Observability

How HARES validates physics correctness at runtime and provides deep
introspection for debugging simulation state.

---

## Invariant Checking

### Compilation Model

All invariant checks live in `hares-core/src/invariants.rs`. The physics,
conservation, non-finite and wiring checks are unconditional: they are
compiled into every build profile and fail the step with a typed
`HaresError` when a check fails.

| Build                                        | Checks active? |
|----------------------------------------------|----------------|
| `cargo build` / `cargo test`                 | Yes            |
| `cargo build --release`                      | Yes            |

`debug_assert!`-style checks on internally-produced values stay gated to
debug builds; every physics, conservation, non-finite and wiring check
runs everywhere.

### Available Checks (InvariantChecker)

These are the conservation-law checks defined in `InvariantChecker`. All are
currently wired into `Dwelling::check_step_invariants`.

| Check                     | Equation                                            | Tolerance                          | Fatal? | Wired? |
|---------------------------|-----------------------------------------------------|------------------------------------|--------|--------|
| `thermal_balance`         | \|Σ (B_d·u contributions) − Σ C_i·ΔT_i/dt + Σ (A_d−I)·x contributions\| < tol | max(1.0, 1e-6 × gross_flux) | Yes    | Yes    |
| `electrical_balance`      | \|P_grid + Σ P_equipment\| < tol                    | max(0.001, 1e-6 × gross_flux) W   | Yes    | Yes    |
| `moisture_balance`        | \|Δm_water − Σ(Q_latent·dt / h_fg)\| < tol         | max(5e-4, 1e-4 × gross_moisture_mass_kg) | Yes    | Yes    |
| `moisture_sorption`       | \|independent_physical_kg − actual_delta_kg\| < tol | max(1.0, 5.0 × gross_moisture_mass_kg) | Yes    | Yes    |
| `zone_temperature_bounds` | T_conditioned ∈ [−50, 80] °C, finite               | —                                  | Yes    | Yes    |
| `unconditioned_zone_temperature_bounds` | T_unconditioned ∈ [−50, 120] °C, finite | —                                  | Yes    | Yes    |
| `tank_temperature_bounds` | T_tank ∈ [0, 100] °C, finite                       | —                                  | Yes    | Yes    |
| `soc_bounds`              | SoC ∈ [0, 1], accumulated error < 0.001            | —                                  | No     | Yes (warn-only) |
| `reactive_balance`        | \|Q_solver − Q_ports\| < tol                         | max(0.001, 1e-6 × max(\|Q_solver\|, \|Q_ports\|)) var | Yes    | Yes    |

**Thermal tolerance** uses gross flux (sum of absolute values of all gain terms)
for the relative component, not net sum — a balanced system with large opposed
fluxes still has floating-point error proportional to gross magnitude. The 1.0 W
floor prevents division-by-zero when gains are near zero.

**Moisture** uses h_fg = 2,501,000 J/kg (latent heat of vaporisation at 0 °C).

### The run-level energy closure report

The per-step tolerance admits each step's thermal residual silently, and
integrated over a year the tolerance's 1 W floor admits at most 8.76 kWh
of bias a run never had to show anyone (1 W over the year's 31,536,000 s).
`RunHealth::energy_closure` makes the accumulation visible: every
production step (warm-up excluded) integrates the same three terms
`thermal_balance` checked into run totals stated as Wh (`stored_delta_wh`,
`Σ C_i·ΔT_i/dt` over every node; `delivered_end_use_wh`, the equipment
ports' metered delivery, per zone in `zones[]` beside each zone air
node's own storage; `tolerance_gross_wh`, `Σ|q_gains|` per step, the
quantity the per-step relative tolerance scales with; the kilowatt-hour
form of any of them divides by 1000). The solver's gains and conduction
terms themselves are NOT published: they are the step map's affine
decomposition against a 0 C boundary reference, each carrying a
component proportional to the absolute boundary temperatures that
cancels only in the residual, and read as a house's gains and envelope
conduction they state three orders beyond the dwellings' own loads.
`residual_wh` integrates the per-step
residual itself, and `residual_ppm_of_gross()` denominates it against the
integrated tolerance gross. The report is telemetry, never a health event: a
residual outside the per-step tolerance already quarantines the dwelling.
The identity's definition and the witnesses are recorded in
`docs/PHYSICS_DECISIONS.md` ("The run-level energy closure identity"); the
fleet folds the per-home residual distribution (mean, p99) and the
warm-up days-run per dwelling through `FleetResult::energy_closure_telemetry`.

### Active Checks in Dwelling::check_step_invariants

These fire every timestep after solver resolution but before port zeroing:

| Check                               | Error Variant             | What it validates                                              |
|-------------------------------------|---------------------------|----------------------------------------------------------------|
| `timestep_dt`                       | `InvariantViolation`      | dt > 0 and finite                                              |
| `zone_temperature_bounds`           | `InvariantViolation`      | Conditioned zone temps within [−50, 80] °C; unconditioned within [−50, 120] °C |
| `electrical_net_finite`             | `InvariantViolation`      | `electrical_solver.net_active_w()` and `electrical_solver.net_reactive_var()` are finite (always-on; fires in all builds) |
| `zone_temperature_nan`              | `InvariantViolation`      | All zone temperatures are finite — NaN propagates silently through output recording and control (always-on; fires in all builds) |
| `electrical_balance`                | `InvariantViolation`      | Solver net matches port accumulation: \|solver + ports\| < max(0.001, 1e-6 × gross_flux) W |
| `reactive_balance`                  | `InvariantViolation`      | Solver reactive net matches port accumulation: \|q_solver − q_ports\| < max(0.001, 1e-6 × gross_reactive_flux) var |
| `thermal_balance`                   | `InvariantViolation`      | Full-system energy conservation: external (B_d·u) + coupling (h) = stored (C·ΔT/dt) + envelope conduction ((A_d−I)·x) |
| `humidity_payload_finite`           | `InvariantViolation`      | Every value in humidity domain payload is finite               |
| `moisture_balance`                  | `InvariantViolation`      | Moisture mass conservation: independently-tracked sources/sinks match solver output |
| `soc_bounds`                        | none (warn-only)          | Battery/EV SoC ∈ [0, 1]; warns if out of range (non-fatal)    |
| `electric_fuel_in_fuel_accumulator` | `InvariantViolation`      | Electric power routes through ElectricalAccumulator, never fuel accumulator |
| `fuel_observer_coverage`            | `InvariantViolation`      | All non-zero fuel accumulator slots have observer coverage     |
| `hvac_power_non_negative`           | `NegativeDeliveredEnergy` | HVAC heating ≥ 0 W, cooling ≤ 0 W (signed convention)         |
| `hvac_accumulator`                  | `NegativeDeliveredEnergy` | Per-zone cumulative heating/cooling sign-consistency           |
| `port_core_electrical_consistency`  | `Equipment`               | Per-equipment port reactive delta == CoreOutput flows.reactive_power_var.unwrap_or(0.0) (VAR) (unconditional); catches sign errors, missing REACTIVE cap, and port-vs-CoreOutput drifts |
| `nan_screen`                        | `NanDetected`             | Key float values screened for NaN before residual computation |

### Error Reporting

Fatal violations produce one of three error variants, depending on the check:

**`HaresError::InvariantViolation`** — used by most checks:
`thermal_balance`, `electrical_balance`, `moisture_balance`, `moisture_sorption`,
`equipment_step_order`, `electric_fuel_in_fuel_accumulator`, `fuel_observer_coverage`,
`tank_temperature_bounds`, and all temperature / finite-value checks.

```rust
HaresError::InvariantViolation {
    check_name: String,   // e.g. "thermal_balance"
    value: f64,           // actual residual or offending value
    tolerance: f64,       // threshold exceeded (0.0 for bounds checks)
}
```

**`HaresError::NanDetected`** — used by `nan_screen`:

```rust
HaresError::NanDetected {
    step_index: u64,         // timestep where NaN was detected
    zone_id: Option<ZoneId>, // affected zone, if known
    value_name: String,      // name of the NaN-bearing value
}
```

**`HaresError::Equipment`** — used by `port_core_electrical_consistency`:

```rust
HaresError::Equipment(
    "port/core electrical consistency violation for '<name>': <detail> \
     (port deltas this step: load <W> W, generation <W> W, reactive <var> VAR)"
)
```

**`HaresError::NegativeDeliveredEnergy`** — used by `hvac_power_non_negative` and `hvac_accumulator`: 

```rust
HaresError::NegativeDeliveredEnergy {
    zone_id: Option<ZoneId>, // affected zone
    field: String,           // e.g. "hvac_heating_w", "total_cooling_wh"
    value: f64,              // violating value
    step_index: u64,         // timestep where violation was detected
}
```

A caller that pattern-matches only on `HaresError::InvariantViolation` will
silently miss violations from `Equipment` (port/core consistency), `nan_screen`,
`hvac_power_non_negative`, and `hvac_accumulator`. All four variants halt the
dwelling simulation — no silent corruption.

### Equipment Step Failures

An equipment whose `step()` returns an error is rolled back rather than
ending the run at once: its port contributions are removed, the failure is
logged as a run warning naming the equipment and counted in
`RunHealth::port_rollbacks` (every build profile), and the step continues
without it. The rollback restores the ports but keeps the equipment's
committed internal state, so a state mutation the equipment committed
before erroring (a tank node heated, a pack charged) is energy the step's
accounts no longer explain: the state's energy delta across the failed
step (the `Equipment::stored_energy_j` reading before the step and after
the rollback) is counted in `RunHealth::discarded_state_energy_wh`, and
the run's first nonzero event raises a warning naming the equipment and
the energy. For that step the equipment delivered nothing: the consistency
checks skip it, and the recorded flows (per-equipment and end-use power,
the frame's flow and telemetry columns, `DwellingTelemetry` power, the next
step's electrical summary, `Dwelling::reported_core_output` and Python's
`Dwelling.equipment()`) report zero for it, while its state columns
(mode, setpoint, SOC, speed, defrost state, and the verbosity-8 temperature,
timer and EV connection columns) keep its committed state. A PV's
irradiance column is the absorbed irradiance its step computes, so a failed
step reports zero there too. Two readers keep the last known values instead:
the actors' `equipment_core` snapshot (the previous successful step's core
output) and the equipment telemetry, including Python's
`Equipment.telemetry()`.

A failure that repeats on the next step comes from the equipment's state or
configuration, not from one step's inputs, so the run errors
(`HaresError::Simulation`, naming the equipment and its last failure) once
one equipment fails more than `SimulationConfig::max_consecutive_step_failures`
consecutive steps. The default, 1, tolerates an isolated failure; 0
tolerates none. The streak is reset by a successful step and is part of the
checkpoint. The error arrives part way through a step, after earlier
equipment has already stepped, so the run is over: every later step,
`save_checkpoint` and `restore_building_state` return it again without
stepping, snapshotting or restoring anything. `load_checkpoint` (Python
`load_state`) replaces all of the half-stepped state, so a successful load
resumes the run from the checkpoint.

`ExecutionStage::EnvelopeResolution` is reserved for the domain solvers:
equipment declaring it is rejected at registration, since no step loop runs
it.

### The Per-Equipment Enforcement Block and Its Cost

Beside the whole-run checks above, each equipment's own step carries an
enforcement block. Before the step, the pipeline captures the pre-step
rollback ports from cached per-equipment metadata: audited built-in equipment
that opts into `Equipment::writes_only_declared_ports` captures only its
resolved declared slots, while external, host, Python, and arbitrary custom
equipment keeps the full-table `rollback_ports.copy_into` capture by default.
On success, every equipment validates its core-output contract
(`validate_core_contract`, warnings landing in the run's log stamped with the
step) and port/core electrical consistency
(`validate_port_core_electrical_consistency`). The declared-capability
presence check in `validate_core_contract` packs populated fields into the
same `u16` bitmask as `CoreCapabilities` so missing and undeclared fields
resolve from one presence bitmask instead of one branch per field, and the
rejections and plausibility warnings format their messages only in cold
helpers when they trigger. HVAC equipment also runs the aggregate and
applicable per-zone thermal consistency checks; the aggregate check sums
resolved thermal indices for declared-scope equipment and the full table
otherwise, while multi-zone equipment checks each bound zone's cached slot. On
failure, declared-scope equipment restores only its captured slots and records
the scoped discarded totals, while full-table equipment swaps the complete
`ports` and `rollback_ports` tables as before. The block runs unconditionally
in every build profile.

The block's share of a step is measured, not assumed: the `invariant_cost`
bench (`benches/invariant_cost.rs`, gated by the CI bench job like every
other bench) steps the single-equipment synthetic roster and the
eight-equipment HPXML roster with the block on and off. The off state is a
dwelling-scoped measurement switch
(`Dwelling::set_step_validation_enabled`, `#[doc(hidden)]`): it skips
exactly that block for that dwelling's steps, nothing else, and it also
forfeits the capture a failed equipment step's rollback restores from, so
it is the bench's comparison arm, never a supported run mode; construction
enables the block and no run path clears it. The bench's witness runs
before anything is timed: a dwelling carrying contract-violating equipment
fails its step naming the violation in the default and re-enabled states
and runs the same violation clean in the off state, for both the
core-output contract's and the consistency check's violation flavors. The
capture, the block's third site, has its own case: in a step whose first
equipment deposits 1 kW and whose second fails after depositing, the
default state's rollback restores the deposit and the step completes,
while the off state's rollback swaps in the snapshot the skipped capture
never wrote, and the step's always-on electrical consistency check names
the lost contribution. The difference between the on and off arms is
therefore the block's own cost estimate. The same witness runs at suite cost
in the bench_construction suite.

The on and off arms are separate Criterion benchmarks at the group's
10-sample minimum; Criterion reports a median point estimate for each arm,
not paired samples, so the `on - off` values below are arithmetic
differences between those two medians. The following descriptive medians
were recorded on the same host and toolchain (neither the host nor the
toolchain is recorded with these numbers), comparing the full-table build at
commit `4f87fc77d` with the declared-port-scope build in three alternating
runs of `cargo bench -p hares-core --bench invariant_cost --locked`
(Criterion `bench` profile, 10-sample minimum; median estimate in
milliseconds per timed iteration of 480 steps on `small` and 96 steps on
`large`):

| Physics profile | Roster | Full-table `on` | Full-table `off` | Full-table `on - off` | Declared-scope `on` | Declared-scope `off` | Declared-scope `on - off` |
|---|---|---:|---:|---:|---:|---:|---:|
| `fast` | `small` | 1.540 | 1.504 | 0.037 | 1.530 | 1.518 | 0.012 |
| `fast` | `large` | 1.218 | 1.136 | 0.082 | 1.199 | 1.142 | 0.057 |
| `accurate` | `small` | 2.919 | 2.842 | 0.077 | 2.939 | 2.893 | 0.046 |
| `accurate` | `large` | 1.967 | 1.920 | 0.047 | 1.983 | 1.932 | 0.051 |

The published table records one median per arm without per-run spread or
sample distribution, so these numbers are descriptive and the between-build
differences are not a noise bound or a significance claim.

### Ordering Contract

```
Equipment::step()          ← accumulates into PortSlots
ThermalSolver::resolve()   ← reads ports, produces DomainUpdate
check_step_invariants()    ← reads solver net + port accumulators
ports.zero()               ← resets accumulators for next step
```

`check_step_invariants()` reads both `self.electrical_solver.net_active_w()` and
`self.ports.electrical.net_active_w()` to compare them (both W). It must run before
`ports.zero()` clears the accumulator side of that comparison.

---

## Observer System (Zero-Cost Debugging)

### Feature Gate

The entire observer module is gated by `#[cfg(feature = "observe")]`. When
disabled, every observation site in `run_timestep` compiles away — zero runtime
overhead in production builds.

### Data Model

A `StepSnapshot` captures the complete state at every phase boundary of a single
timestep. All phase fields are `Option<T>` — they are populated incrementally
as each phase completes:

```
StepSnapshot
├── step_index: u64
├── timestamp: DateTime<FixedOffset>
└── phases: PhaseSnapshots
    ├── post_environment:          Option<EnvironmentCapture>
    ├── post_dispatch:             Option<DispatchCapture>
    ├── post_nonthermal_equipment: Option<EquipmentPhaseCapture>
    ├── post_thermal_equipment:    Option<EquipmentPhaseCapture>
    ├── post_solvers:              Option<SolverCapture>
    └── post_zone_update:          Option<ZoneUpdateCapture>
```

#### EnvironmentCapture

Captured after environment update (weather load + schedule advance). Gives you
the starting conditions before equipment runs.

- Outdoor conditions: `outdoor_temp_c`, `ghi_w_m2`, `wind_speed_m_s`, `mains_temp_c`
- Zone state vectors: `zone_temps_c`, `zone_humidity_ratios` (both `Vec<(ZoneId, f64)>`)

#### DispatchCapture

Captured after control dispatch and updated by later ideal-capacity
reconciliation before thermal delivery. `signals` records every dispatched
control signal in dispatch order with its target, priority, and delivery
outcome, including any earlier ideal-capacity solve when the interlock runs
one and the pre-thermal refresh. `same_tier_conflicts` records same-priority
requests whose outcome depends on their FIFO order.

#### EquipmentPhaseCapture

Captured twice — once after independent+electrical equipment, once after thermal
equipment. Contains per-equipment observations and the accumulated port state
after the phase.

Each `EquipmentObservation` includes:
- Identity: `name`, `equipment_type`, `end_use`
- `telemetry` — equipment-specific operating state (mode, capacity, COP, etc.)
- `port_declarations` — what ports this equipment registered at init
- `contribution` — what this equipment added to ports during its `step()` (the delta)
- `pre_step_ports` — snapshot of accumulators visible to this equipment before it stepped

#### How Contributions Are Computed

Equipment contributions are derived by diffing `PortSlots` before and after
each equipment's `step()`. The diff logic in `observer_capture::diff_ports`
matches ports by identity (`ZoneId` for thermal, `(LoopId, FluidType)` for
fluid) rather than positional index, and suppresses noise below thresholds:

- Thermal: `f64::EPSILON` (~2.2e-16 W)
- Fluid flow: 1e-6 kg/s

For fluid ports, individual equipment supply/return temperatures are
back-calculated from the flow-weighted mean accumulator:

```
T_supply_equip = (T̄_after · ṁ_after − T̄_before · ṁ_before) / Δṁ
```

This avoids requiring equipment to report temperatures separately.

#### SolverCapture

Captured after all four domain solvers run. Contains:
- `thermal_update`, `humidity_update`, `electrical_update`, `fluid_update` — all `DomainUpdate`
- `envelope_gains: EnvelopeComponentGains` — component-level gain breakdown

The `EnvelopeComponentGains` struct breaks down every thermal input to the
envelope solver:

| Field                    | Unit | Description                                  |
|--------------------------|------|----------------------------------------------|
| `window_solar_w`         | W    | SHGC × IAM × area × POA                     |
| `opaque_solar_lwr_w`     | W    | Gross exterior solar + LWR absorbed at the skin — an outside-face boundary condition, not a zone load (net-to-zone: `wall/floor/roof_heat_gain_w`) |
| `interior_lwr_w`         | W    | Interior longwave radiation exchange         |
| `infiltration_w`         | W    | Infiltration sensible (indoor zone)          |
| `ventilation_w`          | W    | Forced mechanical ventilation sensible       |
| `natural_ventilation_w`  | W    | Natural ventilation sensible                 |
| `port_convective_w`      | W    | Total equipment port convective (HVAC + loads) |
| `port_radiant_w`         | W    | Total equipment port long-wave radiant, distributed to the interior surfaces |
| `port_shortwave_w`       | W    | Total equipment port short-wave (visible light), absorbed by the interior surfaces as transmitted diffuse solar |
| `hvac_heating_w`         | W    | HVAC heating contribution                    |
| `hvac_cooling_w`         | W    | HVAC cooling contribution                    |
| `residual_ideal_hvac_w`  | W    | Signed sequential-allocation residual ideal capacity, excluded from physical HVAC delivery |
| `internal_gain_w`        | W    | Appliances, lighting, occupancy: convective, radiant and short-wave |
| `jacket_loss_w`          | W    | Equipment shell losses summed across all modeled zones |
| `indoor_jacket_loss_w`   | W    | Equipment shell losses deposited into the indoor zone |
| `duct_loss_w`            | W    | Signed active-direction duct loss in modeled unconditioned zones, zero when duct-zone exchange assists the active delivery direction (duct heat gain to the airstream in heating, or duct heat removal from the airstream in cooling) |
| `infiltration_by_zone`   | W    | Per-zone infiltration breakdown              |
| `interior_lwr_by_zone`   | W    | Per-zone interior LWR net heat gains         |
| `by_zone`                | -    | Sorted per-zone wall/floor/roof/window/internal-mass/interzone, airflow, LWR, internal-gain, HVAC, and residual gains |

#### ZoneUpdateCapture

Captured after thermal + humidity updates are applied to zones.
Final `zone_temps_c` and `zone_humidity_ratios` (both `Vec<(ZoneId, f64)>`).

### Dwelling API

| Method                 | On         | Description                          |
|------------------------|------------|--------------------------------------|
| `enable_observer(n)`   | `Dwelling` | Activate observer ring buffer with capacity n |
| `drain_observations()` | `Dwelling` | Extract and clear all snapshots      |
| `observer_buffer()`    | `Dwelling` | Borrow buffer for read-only access (`Option<&ObserverBuffer>`) |

`ObserverBuffer` itself is a FIFO ring buffer (`VecDeque<StepSnapshot>`) that
evicts the oldest snapshot when at capacity. It exposes `last()`, `snapshots()`,
`len()`, `is_empty()`, and `drain()`.

---

## Diagnostic CSV Output

Enabled by the run's diagnostics request (`SimulationConfig.diagnostics`,
the `diagnostics` keyword in Python). The catalogue always declares the
diagnostics block; the request appends it to the report schema and enables
the per-step capture. Without the request, a run emits no diagnostics
columns and performs no per-step diagnostics capture. The columns are
written through the report's own destination, so a file report
(`Destination::Csv`) writes the CSV and a `Destination::Memory` report
keeps the frame readable through `flushed_batches`.

### Columns

Per-timestep: `step`, `timestamp_s`, `outdoor_temp_c`, `electrical_net_w`, `electrical_net_var`

The electrical pair is SI: `electrical_net_w` is watts and
`electrical_net_var` is the base SI `var` (identity, never scaled to
`kVAR`). The `kVAR` reporting columns (the total and the per-equipment
reactive power columns) stay in `kVAR`.

Per-zone (repeated for each zone): `zoneN_temp_c`, `zoneN_thermal_gain_w`,
`zoneN_latent_gain_w`

Extended fields (populated when available):
- Per-equipment: name, mode, electric_w, reactive_var, sensible_gain_w
- Envelope breakdown: window_solar, opaque_solar_lwr, interior_lwr,
  infiltration_by_zone, internal_gain, port_convective

---

## HVAC Control Notes (Physics-First)

- Single-speed compressor equipment (ASHP heater and AC cooler) now runs binary
  on/off per timestep when thermostat is calling, rather than synthetic partial
  modulation from setpoint error.
- Mini-split multi-speed cooling keeps fractional runtime behavior near
  setpoint; this path is intentionally preserved.
- ASHP HP lockout now uses a small hysteresis band (default 0.5 C) to avoid
  threshold chatter and nonphysical HP/ER spikes when minute-level weather
  interpolation crosses the lockout threshold.

---

## Debugging Workflows

### Thermal Runaway

1. Enable the diagnostics request (`SimulationConfig.diagnostics = true`) with a report whose destination writes the frame
2. Plot `zone1_temp_c` vs `outdoor_temp_c` — look for divergence
3. Enable observer, drain snapshots around the divergence timestep
4. Inspect `SolverCapture.envelope_gains` — which component is unbounded?
5. Check `EquipmentContribution.thermal` — is HVAC fighting itself?

### Equipment Not Firing

1. Enable observer, inspect `EquipmentObservation.telemetry` for the equipment
2. Check `contribution` — all zeros means `step()` ran but produced no output
3. Check `pre_step_ports` — is a prerequisite (e.g., fluid flow) missing?
4. Inspect control dispatch: was a `DispatchRequest` generated for this equipment?

### Energy Balance Violation

1. The `InvariantViolation` error names the failing check and reports the
   residual and tolerance
2. Enable observer to capture the failing timestep
3. For `electrical_balance`: sum all equipment `electrical_load_w` +
   `electrical_gen_w` contributions and compare with solver net

### Reactive Power / Power Factor Wrong

When per-equipment or total reactive power doesn't match expectations:

1. **Check per-equipment Q telemetry** at verbosity ≥5: every equipment gets a `{name} Reactive Power (kVAR)` column (regardless of fuel type — gas equipment with electric parasitics emits Q too); equipment with `REACTIVE` capability populates it from `CoreFlows::reactive_power_var`, others read 0.0. Row zero means either the equipment is off, has `pf=1.0`, has the pf=0 sentinel (no reactive configured), or lacks `REACTIVE` capability.
2. **Inspect observer contribution diff**: `EquipmentContribution.electrical_reactive_var` shows what each equipment contributed to the reactive port accumulator in its `step()`. The sum of contributions must match the port accumulator delta.
3. **Check reactive_balance residual**: if `reactive_balance` is failing in debug builds, the invariant error reports `q_solver`, `q_ports`, residual, and tolerance. A non-zero residual with balanced active power typically means one equipment is pushing reactive power but not declaring `REACTIVE` capability, or a sign inversion between port and CoreOutput.
4. **Verify ZIP/PF config resolution**: for each equipment, trace the config chain: `EquipmentConfig.zip` sidecar → `zip_defaults_for_class(&ochre_class)` → `constant_power()`. If `ochre_class` is a variant not in the class table (e.g. a misspelled HPXML class name), the fallback is `constant_power()` with pf=0 sentinel → Q=0 silently.
5. **Check PF value**: the `Power Factor (-)` column (verbosity ≥5) is derived as `|P| / sqrt(P² + Q²)` — if it's 1.0 but Q is non-zero, the column derivation or sign handling may be wrong.
6. **Inspect the diagnostics frame** (a run with `SimulationConfig.diagnostics = true`): `electrical_net_var` is the solver's total reactive power in SI `var`, while `Total Reactive Power (kVAR)` and the per-equipment `Reactive Power (kVAR)` columns stay in `kVAR`.

### Humidity Drift

1. Compare `EnvironmentCapture.zone_humidity_ratios` (start of step) with
   `ZoneUpdateCapture.zone_humidity_ratios` (end of step)
2. Inspect latent gains in equipment contributions
3. Check infiltration moisture via `humidity_update`

### OCHRE Parity Drift Breakdown

Use the dedicated diagnostics script to generate aligned HARES-vs-OCHRE
timeseries, ranked channel errors, and observer-derived envelope/equipment
gain breakdowns:

```bash
UV_CACHE_DIR=/tmp/uvcache MPLCONFIGDIR=/tmp/mplconfig \
uv run --no-sync --group ochre python tests/python/parity_diagnostics.py \
  --fixture tests/fixtures/parity/cz4a_ashp_hpwh \
  --out-dir /tmp/parity_diag_ashp
```

Artifacts include:
- `channel_metrics.csv` (MAE/RMSE/bias by mapped channel)
- `aligned_series.csv` (aligned OCHRE/HARES/diff timeseries)
- `hares_observer_components.csv` (observer gains and equipment thermal sums)
- `timeseries_overlay.png`, `channel_differences.png`,
  `hares_observer_envelope_and_equipment.png`

Observer contract for this workflow: envelope gain keys are read directly from
`StepSnapshot.post_solvers` (flattened shape), not from a nested
`envelope_gains` object.

### OCHRE Parity Drift (HVAC)

When parity fails but simulation status is healthy, debug from output contracts
first, then physics.

1. Validate output schema level:
   - Runtime state fields (`Setpoint (C)`, `Capacity (W)`, `COP (-)`) require
     high verbosity (`>= 8`) and must not be asserted at low verbosity fixtures.
2. Run ASHP peak parity oracle:
   - `cargo test -p hares-core --test alignment_oracles_regressions ochre_ashp_fixture_peak_hvac_power_aligns -- --nocapture`
3. Dump peak-row runtime channels:
   - `cargo test -p hares-core --test alignment_oracles_regressions debug_ashp_peak_columns_observe -- --ignored --nocapture`
4. Dump channel-level timestep deltas (HARES vs reference):
   - `cargo test -p hares-core --test alignment_oracles_regressions debug_ashp_channel_delta_report -- --ignored --nocapture`

These diagnostics separate two failure classes:
- Output/telemetry wiring defects (columns missing, all zeros, wrong verbosity gate).
- Physics/control mismatches (peaks, MAE/RMSE drift with correctly populated channels).

### Output Contract Guardrails

For per-equipment columns in recorder output (`Dwelling::record_step`):

- `Setpoint (C)` must come from telemetry setpoint keys, not defaults.
- `SOC (-)` must come from `CoreOutput.state.soc`.
- `COP (-)` must come from equipment telemetry COP key.
- Capacity-like columns must use physically meaningful telemetry/state values only
  (no synthetic fallback constants).

---

## Source Files

| File | Purpose |
|------|---------|
| `hares-core/src/invariants.rs` | InvariantChecker — conservation law checks (incl. `check_reactive`) |
| `hares-core/src/observer.rs` | Observer types and ObserverBuffer |
| `hares-core/src/observer_capture.rs` | Capture functions and port diffing (per-equipment reactive delta) |
| `hares-core/src/diagnostics.rs` | Post-hoc diagnostics accumulator (the diagnostics request's checks) |
| `hares-core/src/dwelling/mod.rs` | Integration: the step entry, `check_step_invariants`, the equipment contract check and the rollback and success recorders |
| `hares-core/src/dwelling/step_pipeline.rs` | The nine step legs: the observation capture sites and the per-equipment `validate_port_core_electrical_consistency` calls |
| `hares-envelope/src/thermal_solver/config.rs` | EnvelopeComponentGains |
| `crates/hares-types/src/equipment.rs` | `validate_port_core_electrical_consistency` — port/CoreOutput reactive consistency validator |
