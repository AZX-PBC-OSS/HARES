# Grid Outage and Islanding Behaviour

This document defines HARES's outage/islanding semantics and the physically
correct behaviour of every electrical equipment family during a utility
outage. It generalizes the water-heater precedent
([water-heater.md: Grid Outage Behaviour](equipment/water-heater.md#grid-outage-behaviour))
to all equipment.

## Semantics

Two distinct concepts, both carried in `GridState` (`hares-types`):

| Concept | Field / method | Meaning |
|---------|----------------|---------|
| Utility outage | `voltage_pu == 0.0` (`GridState::grid_outage()`) | The distribution feeder is dead. Set externally: scenario config, `Dwelling::set_grid_voltage(0.0)`, `Fleet::set_grid_voltage*`, or the `grid/voltage` topic's 0.0. (The HELICS voltage topic carries the outage itself: exactly 0.0 is the outage signal, and values outside [0.5, 1.5] pu are refused with the last valid value held, per docs/cosim.md's boundary contract.) |
| Bus energization | `GridState::bus_energized(bus_id)` / `GridState::bus_voltage_pu(bus_id)` | Whether the **home's bus** (`BusId::MAIN`) carries voltage. During an outage, an island-capable source holds the bus at nominal (`island_bus_voltage_pu == Some(1.0)`); otherwise the bus is dead. |

The dwelling resolves bus energization at the start of every timestep:
during an outage, an island-capable source holds the bus at 1.0 pu (the
formation condition and its one-step lag are below).
The formation condition reads the previous step's outage and the source
availability (both end-of-previous-step state) beside the step's own
utility voltage, so island formation takes effect with a one-step lag:
an outage's first step is a dead-bus step, and the island forms on the
step after. A formed island collapses when its source dies, also one
step after the availability ends (restoration collapses it on the
restoration step itself).

A roster change that removes or replaces a bus's energizing source, or
re-couples its bypass input, re-resolves the retained between-steps grid
against the surviving sources' availability immediately, so a checkpoint
taken before the next step cannot persist an island no surviving source
backs. A roster change that leaves a bus's backing and coupling chain
unchanged keeps its retained step, so ordinary depletion still collapses
only on the next step.

Island sources:

- **Battery**: grid-connected and dischargeable: SOC above its effective
  floor (`min_soc`, narrowed by any SOC-target window), hardware discharge
  capability, cell temperature above the discharge cutoff, AND grid-forming
  (`grid_forming` flag, default true; set false for grid-following-only
  inverters). A demand-response shed does not withdraw availability: it is
  a grid-supporting curtailment of grid interchange, and the islanding
  function is grid-forming (IEEE 1547-2018 separates the two), so a grid
  operator's DR event must not reach through the outage gate and remove
  the only source serving the home. For the same reason the DR fraction
  does not scale the battery's dispatch while islanded: an island has no
  interchange to curtail.
- **Generator**: enabled (self-consumption control active, or an explicit
  positive setpoint) AND grid-forming (`grid_forming` flag, default true).
  Fuel is modeled as unlimited (no on-site tank model). In `standby_mode`
  (default false), the generator runs ONLY during an outage; it remains
  idle during normal utility operation but still reports
  `island_source_available()` so the dwelling can form an island when the
  outage occurs.
- **EV**: plugged in at home **and actually delivering V2L/V2G export**:
  the previous step's delivered export is positive, the pack sits above
  the commanded leg's effective discharge floor, and DR is not commanding
  a full shed. A merely plugged-in EV is not counted (most EVSEs cannot
  island a home), and neither is a commanded discharge the floor or a DR
  shed curtailed to zero watts: an island held by a source that delivers
  nothing runs every load on phantom power. Islanding takes effect one
  step after the export it reads, and the formation's own outage lag
  applies on top: a home whose V2G export was already running at the
  outage's start islands on the outage's second step. The first
  (dead-bus) step still books the vehicle's export, because its discharge
  is never gated on the bus, and that booking is what keeps the
  delivery-keyed availability true across the transfer; gating it would
  make an EV-held island unreachable. Once the delivery stops, the next
  step's formation reads no source and the bus dies.
  The event's fraction scales the EV's islanded dispatch itself (export
  and charge), unlike the battery's: the EV's availability keys on the
  delivery, so a delivery the shed could not touch would keep the island
  alive through a full event. A partial event's shortfall therefore
  surfaces as `island_unserved_w`, and a full event's zero delivery
  collapses the island.
- **PV is never an island source**: it is a grid-following inverter
  (IEEE 1547) and cannot form a bus on its own.

Grid-forming capability (transfer switch / grid-forming inverter) is
controlled by the per-equipment `grid_forming` flag (default true). Setting
`grid_forming = false` prevents a source from declaring island availability
even if it is otherwise enabled and capable; setting `standby_mode = true`
on a generator makes it dispatch ONLY during outages (transfer-switch
behaviour) while still reporting availability for island formation.

## The gating rule

**Loads gate on `bus_energized(bus_id)`, never on raw `voltage_pu == 0.0`.**
Gating happens at the **control level** (the root of dispatch, the
water-heater precedent), so delivered energy ≡ metered energy by
construction: a gated element/compressor/fan produces no heat *and* no
draw, never "zero reported power with full delivered heat."

**Sources do not gate on the bus**: they are what keeps it energized.

Voltage-dependent physics (ZIP real-power scaling, reactive power) evaluates
at `bus_voltage_pu(bus_id)`: islanded equipment sees nominal voltage; a dead bus
produces no power and no vars. The electrical solver
(`ElectricalSolver::effective_load_scale`) holds the ZIP scale at 1.0 on a
dead bus so any un-gated (leaked) load stays fully visible at the meter
instead of being ZIP-attenuated: the electrical-balance invariant and the
no-outage regression gate then catch it.

## Island transfer and the switchover step

A backup source declares how it transfers onto its island through
`IslandTransfer` on `BatteryConfig`:

- `IslandTransfer::StepLag` (the default) is the documented one-step lag
  above: the outage's first step is a dead-bus step and the island forms on
  the step after.
- `IslandTransfer::Immediate { switchover_ms }` forms the island on the
  outage's first step, after the declared transfer delay. IEC 62040-3:2021
  Cl. 5.3.4.4 / 5.3.2 make the switchover time a manufacturer-declared
  value (the UPS output class's maximum interruption), never inferred from
  the input-dependency class, so HARES requires it to be declared. The
  declared delay must be a finite, non-negative number of milliseconds that
  completes within one timestep (`switchover_ms < dt_ms`); a delay that does
  not fit is rejected fail-closed at dwelling assembly, advising `StepLag`
  or a larger timestep.

On the transfer step the backed buses are energized for the fraction
`f = 1 - switchover_ms / dt_ms` of the step. Equipment on those buses
serves `f` of its full-step electrical power, reactive power, and
electric-dependent heat and fuel. Gas water-heating heat and fuel, which
do not depend on electrical supply in the model, are unchanged. The
electrical shortfall is
booked as switchover-unserved energy (`switchover_unserved_energy_j` on
`DwellingTelemetry`, per-bus on `bus_telemetry`), never as the island's
`island_unserved_w`. The split is computed cancellation-free
(`served = full * f`, `unserved = full - served`), and the electrical solver
applies each bus's ZIP scale once to both parts, so the served load and
unserved energies close the First Law exactly
(`served_load_J + unserved_J = z * D_raw * dt`, where `served_load_J`
excludes local generation). `switchover_ms = 0.0` serves the
full step. A `StepLag` source keeps the legacy path bit-for-bit.

Only `Battery` declares a transfer policy: a generator and a V2G vehicle
stay main-bus, step-lag sources.

## Electrical sub-buses and inline UPS bypass

A dwelling's electrical system is the main utility bus (`BusId::MAIN`) plus
any non-main sub-buses named by equipment declarations. Equipment carries
its `electrical_bus_id`; a backed sub-bus is energized by its own source
while the main bus is dead, and a whole-home (`backed_buses: None`) source
energizes every declared bus together. The island imbalance is summed per
connected component, so a dead bus never contaminates a live sub-bus and
disjoint islands never cancel.

An inline UPS with `bypass_mode: true` passes its downstream load through
while its AC input bus is live (utility or an upstream island), drawing no
pack energy, and islands its backed buses on input loss. While utility is
up, a bypass UPS's downstream loads appear in `grid_interchange_w` and
`total_power_w` with `BYPASS_ACTIVE == 1.0` and `PASS_THROUGH_POWER_KW`
matching the downstream load; on input loss the switch opens and the UPS
islands its backed bus on stored energy. The declared `pass_through_limit_w`
is a continuous active-power rating checked against the adjusted gross
downstream load before storage commits; a breach fails closed with a typed
invariant error and no SOC mutation (IEC 62040-3:2021 Cl. 5.3.2(j)/(k),
6.4.2.9.1, 6.4.2.10.4; the input-side standby and conversion loss is
excluded per Cl. 5.2.2(f)). An optional `bypass_efficiency` books the
input-side loss; `None` models an ideal switch and warns at init.
`bypass_charge_limit_w` caps or disables utility AC recharge. A sub-bus's
backing source, its pass-through coupling, and the island components are
frozen in the dwelling's bus topology at roster assembly, which fails
closed on a shape the model cannot represent (a non-main generator, V2G EV,
or standalone PV; an unscoped whole-home island source such as a V2L EV or
unscoped grid-forming battery on a sub-bus; two sources on one sub-bus; a
topology cycle).

## Utility restoration

Utility restoration reconnects on the restoration step itself: the step's
own voltage collapses a formed island, so the buses follow the utility
again without a lag (the documented coarse-step choice; IEC 62040-3:2021
Cl. 6.4.2.10.3 and IEEE Std 1547-2018 Cl. 8.2.6). The island-formation lag
applies only to the outage's leading edge.

## Per-family behaviour

During a **dead-bus outage** (utility out, no island source; the outage's
first step is also a dead-bus step when an island source exists, the
formation lag above). During
**islanded operation** every family below behaves exactly as in normal
operation (the bus is at nominal voltage).

| Family | During dead-bus outage | Notes |
|--------|------------------------|-------|
| Electric resistance WH | Elements off: no tank heat, 0 W | Tank evolves as if forced Off; hysteresis resumes on restoration |
| Heat pump WH | Compressor, backup element, standby parasitic off | Off-timer keeps advancing; min-off honoured at restoration |
| Electric tankless WH | Cannot fire: outlet = inlet, 0 W | Resumes on restoration |
| Gas / gas tankless WH | Burner + pilot keep firing; electric parasitics (draft fan, ignition controller) 0 W | Modelling simplification following OCHRE: gas water heating stays available |
| Indirect tank | Unaffected directly | No electrical port, but its boiler force-offs (below), so loop heat stops |
| Central AC / Room AC | Compressor + blower off; **crankcase heater 0 W** | Forced off before ModeOverride/DR handling; thermostat FSM resumes on restoration |
| ASHP / MSHP / GSHP / WSHP heater | Compressor, ER backup, blower, defrost, pan heater, crankcase heater off | ER off-timer bookkeeping advances as for any forced off |
| ASHP / MSHP / GSHP cooler | As Central AC (shared cooling core); ground-loop pump off | Pump follows the compressor |
| Electric furnace / baseboard / boiler | Elements + blower/circulator off | |
| Gas furnace | **Off, no fuel burned** | The blower and burner controls are electric; unlike a gas WH, a forced-air furnace cannot deliver heat without power |
| Gas boiler | **Off, no fuel burned** | Burner controls and circulation pump are electric |
| Ideal HVAC | Off; solver ideal target cleared | |
| Dehumidifier | Off | Humidistat hysteresis resumes on restoration |
| Ventilation (HRV/ERV/exhaust) | Fans off: no airflow, no recovery, 0 W | |
| Scheduled loads (lighting, MELs, …) | 0 W, no gains | Gas scheduled loads are also zeroed: modern gas appliances need electricity (electronic ignition, controls) |
| Event loads / wet appliances | 0 W, no gains; time and schedule state advance, phase/cycle timers run | Cycles that fall during the outage are missed, not deferred |
| EV (charging) | Home charging + battery preconditioning stop; SOC holds; no vars (even on a commanded q-setpoint) | *Away* charging is off-site and unaffected by the home's outage. While **islanded**, charging is clamped to the on-site generation surplus (see Meter behaviour) |
| EV (V2L/V2G discharge) | **Not gated**: the EV is a source; while discharging it islands the home (one-step lag) | With a `der_1547` block on the EV the export leg answers the grid signals when **grid-connected** per the configured grid code; the layer is bypassed on outage steps (both the export leg and the charge leg's frequency response), and the charge leg is the vehicle's load-side behavior that never trips |
| PV | **Inverter trips** (IEEE 1547 anti-islanding): no AC, no DC extraction, no vars | Keeps producing when the home is islanded by a grid-forming source; panel thermal/soiling states evolve either way. With a `der_1547` block configured the inverter also answers the bus voltage and frequency per the selected grid code (the trip tables, the ride-through windows, the enter-service reconnection delay; see `docs/PHYSICS_DECISIONS.md`) |
| Battery (charge) | Blocked: nothing on a dead bus to charge from | Standby electronics and cell heater also 0 W (they are AC loads). While **islanded**, charging is clamped to the on-site generation surplus (see Meter behaviour); a `bypass_mode` UPS recharges from the upstream island instead |
| Battery (discharge) | Dispatching 0 W: a dead bus has nothing to deliver into; discharge capability *is* what energizes it, one step after the outage | A dead bus with a capable battery present is the island's formation lag (the outage's first step); otherwise the battery cannot serve (empty, cold, disconnected, grid-following, or a latched IEEE 1547 trip). A battery with a `der_1547` block answers the grid signals when **grid-connected** per the selected grid code; the layer is bypassed on outage steps (an island source is never tripped off its own island) |
| Generator | **Runs**: an outage is precisely when it runs (self-consumption picks up the house load). In `standby_mode`, runs ONLY during an outage and stays off otherwise. | Never gated; `grid_forming` flag (default true) controls island-source eligibility |

## Meter behaviour

- **Dead bus**: every load is force-gated, PV is tripped, battery/EV draw
  nothing → net grid power is exactly 0 kW. Any non-zero residual indicates
  an un-gated load (kept visible by design; see `effective_load_scale`).
- **Islanded**: loads run and sources serve them; the "grid" channel of the
  electrical solver reports the island's internal balance.
  - **Battery charging is clamped to the on-site surplus**: during a utility
    outage with an energized bus there is no grid to import from, so the
    battery's charging target is capped at the visible Stage-1 generation
    surplus (PV/generator output beyond the loads). An explicit
    `PowerSetpoint` charge command beyond the surplus is curtailed;
    self-consumption is unaffected (it already charges only from surplus).
    Discharge is never clamped: thermal-stage loads step after the battery,
    and a discharge clamp would strand them. A `bypass_mode` UPS is the
    exception: it recharges from the upstream island source's measured
    capability plus the on-site surplus, so a whole-home source can supply it
    in the same step.
  - **EV charging is clamped to the same surplus**: the islanded charge leg
    caps at the Stage-1 surplus exactly as the battery's target does, so an
    11.5 kW EVSE on a smaller island charges at the surplus and the pack's
    SOC credit never exceeds the energy the island's sources delivered.
    Away charging is off-site and unaffected.
  - **Residual imbalance is accounted, not faked**: any remaining net flow at
    the service entrance during islanded operation is reported as
    `island_unserved_w` (load the island sources failed to cover, e.g.
    load beyond `max_discharge_w`; the would-be phantom import) and
    `island_excess_w` (surplus generation the island could not absorb; the
    would-be phantom export) on `DwellingTelemetry` and in the Python
    telemetry/env dict. Both are 0.0 during normal grid-connected operation.
    The two values ride the dwelling checkpoint (v29) beside the aggregate
    electrical solver's last solve, its per-bus and per-island-component
    breakdown, and the environment's resolved grid view, so a restored run
    reads the written run's imbalance and bus energization between the
    restore and its next step.
    Unserved load above 50 W while islanded emits a rate-limited
    `tracing` warning (once per run, debug-level thereafter). Enforcing
    hard island power balance (load shedding, source saturation physics)
    remains out of scope of the outage gate; the accounting makes any
    violation observable instead of letting it appear as phantom grid flow.

## Observability

- Rust: `EnvironmentState::grid`: `voltage_pu` (utility), `bus_voltage_pu(bus_id)`,
  `bus_energized_fraction(bus_id)`, `islanded()`; `DwellingTelemetry`:
  `island_unserved_w`, `island_excess_w`, `switchover_unserved_energy_j`,
  and `bus_telemetry` (per-bus voltage, energization, island state, and
  switchover-unserved energy; empty on a single-bus dwelling).
- Python (`Dwelling.latest_env()`): `grid_voltage_pu`, `grid_bus_voltage_pu`,
  `grid_islanded`, `island_unserved_w`, `island_excess_w`, and (on a
  multi-bus dwelling) `grid_buses`, the per-bus `bus_id` / `voltage_pu` /
  `energized` / `islanded` / `energized_fraction` entries. The same two
  island fields are also getters on the `Telemetry` object.
- Python actors (`env["grid"]`): `voltage_pu`, `bus_voltage_pu`, `islanded`.
- Recorded output columns: on a multi-component dwelling the schema emits
  `Island Component {bus_id} Unserved Power (W)` and
  `Island Component {bus_id} Excess Power (W)` per island component. The
  component is named by its canonical root bus id (always `0` for the main
  bus, otherwise the highest bus in its source's declared non-main scope),
  so a component's column keeps its identity across a mid-run roster change
  rather than shifting to a removed component's slot.

## Testing

Every family has a unit test following the water-heater pattern (off during a
dead-bus outage, unaffected when islanded, correct recovery after
restoration); source-type equipment have source-behaviour tests
(`island_source_available`, un-gated discharge/generation). Dwelling-level
integration tests live in `crates/hares-core/tests/grid_outage_islanding.rs`:
a battery-backed home keeps its loads through an outage, an unbacked (or
depleted-battery) home drops them and meters exactly 0 kW.
