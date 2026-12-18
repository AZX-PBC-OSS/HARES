# EV Charger Equipment Model

[Back to Architecture](../architecture.md)

**Source**: `crates/hares-equipment/src/ev/`

The EV charger models Level 1 and Level 2 residential charging with stochastic driving patterns, SOC-dependent charging curves, temperature derating, and vehicle-to-load (V2L) support.

## Charging Model

### Charging Power Contract

Every configured EVSE rating lives in one shared AC envelope, and each layer
honors the configured value instead of rewriting it into a level band.

**Accepted envelope**: `max_charging_power_w` must satisfy `0 < P <= 43,650 W`
(`EV_AC_MAX_CHARGING_POWER_W`, the shared constant in `hares-equipment`).
`EvConfig::validate` enforces it during equipment initialization, so a
Python-built EV holding an out-of-envelope rating is refused when it joins a
dwelling (its config object alone is not validated), and the HPXML resolver
enforces it on the published `ElectricVehicleCharger/ChargingPower` (watts) at
the document boundary.
The ceiling is the model-supported AC EVSE envelope for nominal 400 V
line-to-line at 63 A three-phase (`sqrt(3) × 400 V × 63 A = 43,647.68 W` under
the IEC 60038 nominal-voltage convention, rounded up to 43,650 W), sized to
catch W-versus-kW unit errors and out-of-envelope ratings. It is a model
envelope, not a standards maximum: IEC 61851-1 scopes AC charging up to
1,000 V and IEC 62196-2 rates the Type 2 connector up to 480 V / 63 A
(`sqrt(3) × 480 V × 63 A = 52,377 W`, 52.4 kW), so the bound is neither a
universal IEC maximum nor an AC/DC classifier. The Level 1
/ Level 2 terminology itself follows SAE J1772 (AC Level 1: 120 V branch
circuits; AC Level 2: 240 V single-phase EVSE).

| Level | Rating source |
|-------|---------------|
| L1 | `max_charging_power_w`, bounded by `l1_current_a × l1_voltage_v` when the circuit is stated explicitly |
| L2 | `max_charging_power_w` |

**No silent clamping**: a valid rating is honored verbatim. A 15 kW L2, a
22 kW three-phase, or a 3.68 kW L1 rating reaches the physics unchanged; the
only bounds are the envelope above, an explicit L1 circuit, and the
operational caps; preset-supplied ratings also carry the preset limit described
below.

**Defaults when charging power is omitted** (legacy ratings, kept for sources
that never state a power): a Python-built EV and an HPXML plug-load
`electric vehicle charging` entry default by size tier, the legacy two-size
EV split: 7.2 kW for the smaller tier, 11.5 kW for the larger. The Python
builder keys on pack capacity (below 56.875 kWh is the smaller tier) and the
plug-load entry on its annual energy (below 1,500 kWh/yr).
An explicit HPXML `ElectricVehicleCharger` system instead requires
`ChargingPower` in watts (no silent default), and links its pack capacity
through the vehicle's `ConnectedCharger/@idref` to
`Vehicles/Vehicle/VehicleType/{BatteryElectricVehicle | PlugInHybridElectricVehicle}/Battery/NominalCapacity`;
a vehicle built from the catalog takes its datasheet rating.

An omitted `charging_level` on any config source defaults to L2
(`Ev::init_typed`). A Python-built L1 EV with omitted `max_charging_power_w`
is level-aware instead of using the L2 size-tier split: when the config
states an L1 circuit, the rating is `l1_current_a × l1_voltage_v`; when it
states no circuit, the rating is the 1,800 W L1 preset default
(`EV_L1_DEFAULT_CHARGING_POWER_W`), matching the four L1 archetype presets.
Because `max_charging_power_w` sets `Ev::rated_power_w`, omitting it on an
L1 EV also bounds `resolved_parameters["max_charging_power_w"]` and away
charging (`Ev::effective_charge_ceiling_w`) to that derived L1 rating, and
lowers the default `charger_capacity_va` (which is
`max(rated_power_w, v2g_max_discharge_w, v2l_max_discharge_w)`, floored by
the V2G/V2L discharge defaults). A user modelling a higher vehicle
onboard-charger rating at away sites than the home L1 circuit passes
`max_charging_power_w` explicitly.

**Archetype preset EVSE limits**: the four L1 driver presets
(`DailyCommuterL1`, `WfhL1Minimal`, `WorkplaceCharger`, `RetireeL1`) carry
`evse_power_limit_w` = 1,800 W; when the preset supplies the rating (with no
explicit power override), that rating is `min(vehicle rating, 1,800 W)`
(`ArchetypePreset::effective_charging_power_w`). The eight L2 presets carry no
limit. The 1,800 W is the nominal 120 V / 15 A branch-circuit breaker rating,
kept for legacy preset continuity; under NFPA 70 (NEC) Article 625.41 an EVSE
is a continuous load limited to 80% of the branch-circuit rating, so a
standard 120 V / 15 A circuit's continuous draw is 1,440 W (`12 A × 120 V`,
the SAE J1772 AC Level 1 case). A user modelling a continuous-rated L1
circuit states it explicitly with `l1_current_a = 12.0, l1_voltage_v = 120.0`
(or `16.0 A` / 1,920 W on a 120 V / 20 A circuit).

**Explicit L1 circuit limits**: `l1_current_a` requires `l1_voltage_v`; there
is no implicit 120 V default, because a current without a voltage has no
physical circuit rating to derive. `l1_voltage_v` without `l1_current_a`
remains allowed (descriptive metadata; the rating is unchanged), and L1
fields on an L2 configuration remain allowed for round-trip compatibility.

**Operational caps** (runtime, layered over the rating): `power_limit_w` is a
hard external ceiling on the home charger's AC input (charge leg plus heater
AC-equivalent, default none); away charging sits on the away site's own EVSE
rating and is not dispatched through it. Demand-response events scale the
allocated total (a commanded zero zeroes the port), and the Ready-By mandate
paces at the average power that lands its target SOC, bounded by the home
EVSE rating.

### HPXML EV Sources

A single HPXML document may declare both published EV forms: a detailed
`ElectricVehicleCharger` (with its linked `Vehicle`) under
`BuildingDetails/Systems`, and a `PlugLoad` with
`<PlugLoadType>electric vehicle charging</PlugLoadType>` under
`BuildingDetails/MiscLoads`. Upstream OpenStudio-HPXML keeps the `electric
vehicle charging` plug load and ignores the detailed vehicle when both
appear in one document (issuing a Schematron warning). HARES deliberately
diverges: the resolver preserves both as two independent EV equipment
instances named `EV` and `Electric Vehicle`. Each carries its own equipment
id, rating, and driver actor, and neither suppresses nor reconciles the other:
there is no deduplication and no source precedence. A document that means one
vehicle should declare one of the two forms, not both.

**Modeled `ElectricVehicleCharger` fields**: `ChargingPower` (W),
`ChargingLevel`, `Amperage` + `ACPowerSourceVoltage` (the L1 circuit), and the
linked vehicle's `Battery/NominalCapacity` (kWh) and
`Vehicle/FuelEconomyCombined`. `FuelEconomyCombined` accepts the HPXML 4.0
electric units `kWh/mile`, `mile/kWh`, and `mpge` (EPA 33.705 kWh per gallon
gasoline equivalent); a liquid-fuel unit (`mpg`, `km/L`), a missing or unknown
unit, or a non-positive value fails the build closed rather than silently
falling back to the default.

**Unmodeled fields are warned, not dropped**: a modeled charger whose linked
vehicle declares `MilesDrivenPerYear`, `HoursDrivenPerWeek`,
`FuelEconomyCity`, `FuelEconomyHighway`, or `FractionChargedLocation`, or whose
charger declares `Count` > 1 or `StandbyPower` > 0, resolves normally and
raises one structured `hpxml` warning naming every such field.
`Vehicle/Mileage` (odometer metadata) is intentionally left unread.

### Power Tapering

- **PyBaMM LUT**: optional 4D curve (soc, temp, c_rate, soh → power_fraction). A configured LUT's temperature axis **is** the temperature-dependent capability — a measured curve already contains the manufacturer's low-temperature derate — so the linear BMS ramp below is *not* multiplied on top of it (one physical effect, applied once)
- **LUT c-rate divisor**: the charge power over the degradation-adjusted rating (`rated × SOH`) — the shared `pack_electrical` rule, the same convention the stationary Battery's nominal capacity follows (OCHRE `Battery.py`, degradation-adjusted nominal). The c-rate is per hour (uom's frequency unit). Temperature enters the lookup only through the LUT's own axes, never through the divisor — a temperature-derated divisor would apply the reversible derate twice (≈1.3× c-rate inflation at 0 °C)
- **Temperature derating** (no LUT): linear ramp from 0% (below `min_charge_temp_c` = 0 °C, the Li-plating cutoff — Battery University BU-410) to 100% (above `full_power_temp_c` = 10 °C)
- **Plating cutoff**: charge power is zero at/below `min_charge_temp_c` unconditionally — including with a LUT, whose measurement regime normally starts above the cutoff; a curve cannot grant permission the BMS physics denies
- **Taper limit**: prevents SOC overshoot: the taper power `(soc_limit - soc) * capacity / dt / efficiency` (W) on the charge leg
- **Supply cap & priority**: at home the charger's AC input (charge leg + heater AC-equivalent) is bounded by `min(rating, power_limit)`; below the plating cutoff the heater takes the bound, above it charging draws first and the heater takes the remainder
- **DR**: the demand-response fraction is a multiplier on the allocated total (a commanded zero zeroes the port)

### Pack Thermal Model

Aligned with the stationary Battery's architecture (one shared pack-electrical home for the terminal-voltage solve and I²R):

- **Thermal mass**: capacity-derived — the pack's kWh capacity × 6.4 kg/kWh × 1000 J/(kg·K) ≈ 480 kJ/K for 75 kWh (Tesla Model 3 LR pack mass; Li-ion cell specific heat at the 800–1100 J/(kg·K) calorimetry band's midpoint) → day-scale relaxation (τ = C/UA ≈ 8.5 h)
- **UA**: area-scaled from the Battery's enclosed-pack 5 W/K (`5.0 × (capacity/13.5)^(2/3)`; 15.7 W/K at 75 kWh)
- **Pack heating**: I²R through the cell resistance only (96S topology, 5 mΩ cells default, `n_series`/`n_parallel`/`cell_resistance_ohm` configurable). The AC→DC conversion loss dissipates in the charger, never the cells
- **Initialization**: explicit `battery_temp_c` config, else outdoor ambient (the Battery's cascade; the EV has no zone)
- **Preconditioning**: a 5 kW pack-preheating heater (Webasto HVH entry class) activates on pack temperature ≤ `heater_threshold_c` (5 °C default) whenever connected with an energized supply — charging, idle, or discharging. The heater is a pack-side DC load covered by the charger's raised import while plugged in (the pack nets zero in the heater-only state); during V2L/V2G it draws from the pack and stops at the discharge floor
- **Drive I²R**: drive energy heats the pack at its equivalent discharge current through the same solve
- **Degradation guard**: the Smith 2017 fit errors loudly on cell temperatures outside the physical envelope [−100, +130] °C; sub-zero operation above that is deliberate, documented extrapolation (the fit's validated domain is 0–55 °C, NREL/CP-5400-67102 Table I)

## Vehicle Archetype

- Capacity: direct config, or `range_miles * 0.325 kWh/mi`, or default 75 kWh
- Charging efficiency: 0.9 default (AC-to-DC)
- SOC limits: `initial_soc` (default 1.0), `soc_max` (default 1.0)

### Driver Archetypes (12 variants)

Stochastic daily driving with log-normal mileage distribution calibrated to
NHTS 2017 VMT data (μ ≈ 3.35, σ ≈ 0.65 for typical ~35 mi/day, CV ≈ 0.73).
Log-normal has natural [0,∞) support, correctly capturing the right-skew
observed in daily VMT without the negative-draw clamping artefact of a
Gaussian parameterisation.

| Archetype | Level | Departure | Duration | Daily mi (mean) | Strategy |
|-----------|-------|-----------|----------|-----------------|----------|
| Daily Commuter L2 | L2 | 08:00 | 10h | 38 | Nightly (22-6, 90% SOC) |
| Daily Commuter L1 | L1 | 08:00 | 10h | 25 | Immediate (100%) |
| Long Commuter L2 | L2 | 07:00 | 11h | 75 | Immediate (100%) |
| WFH Occasional | L2 | 10:00 | 3h | 12/25 wd/we | Low SOC (30%/80%) |
| WFH L1 Minimal | L1 | 10:00 | 2h | 8 | Immediate (100%) |
| Heavy-Use SUV | L2 | 08:00 | 10h | 55 | Nightly (22-6, 90% SOC) |
| Shift Worker | L2 | 06:00 | 9h | 30 | PreDeparture (90%) |
| Weekend Warrior | L2 | 09:00 | 8h | 10/30 wd/we | Low SOC (30%/80%) |
| Workplace Charger | L1 | 08:00 | 10h | 30 | Immediate (100%) |
| Retiree L1 | L1 | 10:00 | 3h | 10 | Immediate (100%) |
| PHEV Commuter | L2 | 08:00 | 10h | 35 | Nightly (22-6, 90% SOC) |
| TOU Optimizer CA | L2 | 08:00 | 10h | 38 | TOU Aware (90%) |

## Availability & Plug-In Policy

- Event-based: daily (arrival_minute, duration_minutes, start_soc, weight) sampling
- **Always** policy (default): plugs in whenever in window
- **LowSoc** policy: plugs in if SOC < threshold (default 0.3); the range-anxiety backstop can also connect the vehicle above that threshold
- Arrival/departure times jittered by configurable fuzz minutes

## Charging Strategy Constraints

Applied in priority order:
1. **Immediate Charge Hold**: if `immediate_target_soc` set and SOC >= threshold, charge blocked until `delay_until_hour`
2. **TOU Peak Avoidance**: charging blocked during peak window `[start_hour, end_hour)` (wrap-around supported)
3. **Ready-By Mandate**: paces the deficit at the average power that lands `ready_target_soc` by `ready_by_hour` (bounded by the home EVSE rating; a deadline in the past reads as tomorrow's - the departure recurs daily). A cancelled trip's deadline is cleared by the driver (`EvClearReadyBy`), so the mandate never outlives its trip.

## Cold-Charge Estimate

The driver's `needed_charge_hours` estimate keys on the equipment's published charge derate. A derated pack on a connected, energized home session with a usable heater is bounded by the supply-aware time to warm the pack to `heater_threshold_c` and hold it there, with the heater capped by the AC charger headroom left after the hold-temperature charge leg, instead of the `1/derate` singularity that would read a temporarily zero charge capability as an infinite wait. A warm pack (`derate >= 1.0`) keeps the exact full-capability arithmetic, and every other derated case (no heater, unplugged, de-energized bus, or ambient loss outrunning the heater) falls back to the instantaneous bound.

## V2L / V2G Discharge

- Enabled via `v2l_enabled` / `v2g_enabled` (default false)
- Negative `PowerSetpoint` triggers discharge (V2G takes precedence when both are enabled)
- Constraints: SOC > the effective floor `max(reserve, commanded min_soc, ready_by_soc)` — `v2l_soc_reserve` 0.2 / `v2g_soc_reserve` 0.3; max `v2l_max_discharge_w` 3000 W / `v2g_max_discharge_w` 5000 W
- The discharge budget covers the **total pack-side draw** — the export converted at `charging_efficiency` plus the heater's DC draw — so the pack never lands below the floor; at the floor both the export and the heater stop

## Control Signals

| Signal | Effect |
|--------|--------|
| `PowerSetpoint` | Direct charge/discharge target (negative = V2L) |
| `PowerLimit` | Maximum charging power cap |
| `SOCTarget` | Primary SOC goal with optional min/max bounds |
| `EvSetReadyBy` | Latch the ready-by deadline (departure hour + target SOC) |
| `EvClearReadyBy` | Clear the latched ready-by deadline (the driver's trip cancellation) |
| `ReactiveSetpoint` | Absolute reactive-power override, positive = absorbing |
| `PowerFactorSetpoint` | Explicit displacement power factor in `(0, 1]` |
| `ReactiveModeRelease` | Return reactive control to autonomous Volt-VAR or the baseline power factor |
| `InverterPriorityMode` | Pin the VA-circle priority (`Watt`, `Var`, or `Cpf`) |

## Driver Mode and Control Ownership

An EV either runs its built-in use simulation or it does not. `EvDriverMode`
selects which, and the mode is the single-writer contract for every control
signal the EV accepts.

| Mode | Built-in `EvDriver:<name>` actor | Owner of the EV's control signals |
|------|----------------------------------|-----------------------------------|
| `Auto` (default) | Attached at assembly, and re-attached by `set_tariff` / `auto_register_actors` | The driver |
| `Manual` | Never attached | The caller |

`Auto` is the default and preserves the pre-existing behavior: the driver
simulates departures, trips, SOC depletion and the charging schedule, so an
external `PowerSetpoint` competes with the driver's own `SOCTarget` and
schedule. `Manual` leaves the EV actorless, so the caller's `ControlSignal`s
are the only writer and nothing overwrites them on Step 0, Step 1, or the
driver's scheduled departure and arrival events.

`driver_mode` is config-backed (`EvConfig::driver_mode`, the Python
`EV(driver_mode=...)` keyword and `EV.driver_mode` property, and the
`"driver_mode"` HPXML override), so the target configuration supplies the mode
across assembly, same-config checkpoint restore, and roster rebuilds (restoring
a checkpoint whose actor roster does not match the target dwelling fails
closed). An omitted or `None` value resolves to `Auto`. A
`Manual` EV that also states an explicit `charging_strategy` or
`plug_in_policy` still parses and validates those fields (malformed input
fails closed) and emits one warning: without a built-in driver the fields are
unused.

Three construction paths decide the driver, and they are mutually exclusive
by design:

- `Dwelling.add_ev(ev)` with `driver_mode=EvDriverMode.Auto` (the default)
  attaches the built-in `EvDriver:<name>`.
- `Dwelling.add_ev_with_driver(vehicle_id, archetype_id, seed)` attaches an
  archetype driver explicitly under the same canonical `EvDriver:<name>`
  name, taking the place of the built-in one.
- `Dwelling.add_ev(ev)` with `driver_mode=EvDriverMode.Manual` attaches
  nothing. Pair the EV with a caller-registered actor
  (`Dwelling.add_actor_by_name`) when an external driver should own it; the
  EV still publishes its nameplate
  pack-preconditioning capability to any registered `EvDriver`, and live
  charging-curve LUT changes reach it through the equipment refresh.

With a `Manual` EV the caller writes every control directly: in Python, an
explicit `ControlSignal.power_setpoint(active_power_w=0.0)` holds the EV idle,
a positive value charges, and a negative value discharges V2L/V2G. `EvPlugIn`
sets the connection state, `EvDrive` debits the pack for a disconnected trip,
and `EvAwayCharge` charges off-site without residential power.

## Port Interactions

```mermaid
graph LR
    EV["EV Charger"]
    EV -->|"charger AC input (charge leg + heater AC-equivalent)"| EL["Electrical Port<br/>(+ = charging, - = V2L/V2G)"]
```

- **Electrical only**: the port carries the charger's AC input alone in every state — import when charging or covering the pack heater, export when discharging (the heater is a pack-side DC load, not an AC-side load; away charging contributes nothing to the residential port)
- No thermal or fuel ports (the pack sits outdoors/garage; its heat is not a zone gain — a documented divergence from the zoned stationary Battery)
- **Operating mode** keys on the pack-side net rate and the export leg, never the port total: `Charging` when the pack nets positive; `Discharging` when the export leg is nonzero (a grid-facing discharge — a negative net from the heater alone is internal preconditioning, not an export); `Heating` for the charger-fed preconditioning state (charge leg zero, heater drawing, the port billing the heater's AC-equivalent); `Standby` for the pack-fed preconditioning state (a commanded V2L/V2G export curtailed to zero — e.g. a GridEmergency DR event — while the heater draws from the pack: energized, zero port, the same label the stationary Battery reports for a commanded-zero discharge); `On` for standby var support, `Off` for all-zero flows

### Smart-Inverter Var Control and Grid-Code Voltage Response

The EV is an inverter-coupled DER (V2G/V2L via DC-link inverter) and IEEE 1547-2018 / SAE J3072 require reactive capability. The EV supports the same smart-inverter var control as the battery, plus the IEEE 1547-2018 Category B autonomous voltage response.

| Signal | Behaviour |
|--------|-----------|
| `PowerSetpoint.reactive_power_var: Some(q)` | Sets absolute var override (finite values accepted) |
| `ReactiveSetpoint { var }` | Direct var setpoint, positive = absorbing |
| `PowerFactorSetpoint { power_factor }` | Sets displacement power factor in `(0, 1]`, selects the explicit power-factor authority, and clears the `q_setpoint_var` override (`None`) |
| `ReactiveModeRelease` | Returns reactive control to the autonomous Volt-VAR response, or to the configured baseline power factor when no Volt-VAR curve is configured |
| `InverterPriorityMode { priority }` | Pins the VA-circle priority (`Watt`, `Var`, or `Cpf`) for the live inverter |

**Config fields**:
| Field | Default | Meaning |
|-------|---------|---------|
| `power_factor` | `1.0` | Displacement power factor; 1.0 = unity (PFC rectifier baseline, bit-identical to legacy behaviour) |
| `charger_capacity_va` | `max(max_charging_power_w, v2g_max_discharge_w, v2l_max_discharge_w)` | Apparent-power rating for the VA circle and Volt-VAR scaling; live `update_der` maps `DerUpdate.inverter_capacity_va` onto this field |
| `der_1547` | unset | The grid-code profile (IEEE 1547 categories, named grid codes, or `custom`) with optional `volt_var`, `volt_watt`, and `priority` blocks |

**Reactive authority precedence**:
1. `ExternalQ` (from `ReactiveSetpoint` or `PowerSetpoint.reactive_power_var`): absolute override in bus var, passed through as-commanded
2. `PowerFactor`: explicit `PowerFactorSetpoint` baseline `Q = P * tan(acos(pf))`, with sign following var flow (charging P > 0 gives Q > 0 absorbing; V2G/V2L discharge P < 0 gives Q < 0 supplying)
3. `Automatic`: the autonomous Volt-VAR curve when configured, otherwise the config's displacement power factor baseline

A `ReactiveModeRelease` returns to `Automatic` with a bumpless transfer: the Volt-VAR filter already tracks the reactive power the inverter delivered, so the next request ramps from the last delivered value through the curve's open-loop response time. Volt-Watt remains active while an external reactive command or power factor governs.

**Three-way export capability split** (fail-closed):

| Export capability | `volt_var` | `volt_watt` | `der_1547` layer |
|-------------------|------------|-------------|------------------|
| V2G (`v2g_enabled`) | supported | supported (signed storage composition) | supported |
| V2L-only (`v2l_enabled` without V2G) | supported while utility-connected | rejected at init and on `update_der` | supported |
| Unidirectional (neither leg) | rejected | rejected | rejected at init and on `update_der` |

**Autonomous voltage response**:
- `volt_var` and `volt_watt` are supported on IEEE 1547 profiles (with Category B defaults and per-field overrides) and on `"custom"` (where every curve coordinate and `open_loop_response_time_s` must be specified explicitly, with no implicit Category B defaults). `"en_50549_1"`, `"as_nzs_4777_2_2020_a2_region_a"`, and `"iec_61727"` define no autonomous voltage response and reject `volt_var` and `volt_watt`.
- Both curves evaluate in IEEE injection-positive space and convert once to the HARES bus convention through `q_bus_var = -q_ieee_inj_pu * charger_capacity_va`.
- Volt-VAR follows the Category B breakpoints (V1..V4 = 0.92, 0.98, 1.02, 1.08 pu; Q1..Q4 = +0.44, 0, 0, -0.44 of the apparent rating), with a 5 s default open-loop response time and a per-technology nighttime default (energy storage stays reactive at zero active power unless `q_at_night` is set false).
- Volt-Watt follows the Category B breakpoints (V1 = 1.06, V2 = 1.10 pu; P1 = 1.0, P2 = 0.0) with a 10 s default open-loop response time. A negative `p2_pu` is a signed storage charging request scaled by the inverter's charge rating; at the default `p2_pu = 0.0`, overvoltage caps export at zero without stopping an existing charge.
- Both curves use `libm::expm1` for the open-loop response lag; `open_loop_response_time_s = 0.0` is the explicit algebraic instant mode.
- A HomePluggedIn bidirectional EV is grid-connected around the clock for Volt-VAR (including idle and charging steps). The autonomous response is absent while Disconnected, AwayPluggedIn, islanded, or de-energized.
- The EV steps the frequency-Watt/trip layer on the export function; the charge leg remains load-side, with storage profiles (`EN 50549-1`, `custom`, `AS/NZS 4777.2`) also governing charge frequency response and away charging left ungoverned.

**Pre-commit VA circle**: the inverter apparent-power circle `P^2 + Q^2 <= S^2` is enforced before the pack energy commits. The active ceiling under the resolved priority (`Watt` holds active power and clips Q, `Var` holds Q and clips active power, `Cpf` scales both to preserve power factor) limits the charge or export leg before `apply_soc_and_thermal`; afterward only the final Q headroom is recomputed from the delivered P, so active power is never curtailed twice and SOC energy matches the committed power exactly. The default priority is `Watt` without a Volt-VAR curve and `Var` with one, unless `Der1547Settings.priority` or `InverterPriorityMode` overrides it.

The legacy path without `volt_var`, `volt_watt`, or an explicit inverter-priority override preserves the pre-existing reactive and real-power arithmetic bit for bit. Both reactive authorities key on the **inverter leg** (the charge/discharge conversion power), never the heater-inclusive port total: a PTC pack heater is resistive and DC-fed, not inverter-coupled, so it produces no vars and consumes no inverter VA headroom.

**A tripped EV delivers zero reactive power**, while a legitimate outage island V2L export is not gated by the reactive gate: an untripped islanding V2L export runs under the outage contract, and a latched trip still clears through its return-to-service procedure.

**Sign convention**: positive = inductive/absorbing vars, negative = capacitive/supplying vars. The same signed value is written to port, CoreOutput, and telemetry (`reactive_power_kvar` key) with no negation.

**Live reconfiguration and read-back**: `Equipment::update_der` validates the capability split, the apparent-power rating (at least the active-power rating while a grid-code layer remains), the profile, and the trip-disable latch before mutating anything. Removing the layer may instead restore the legacy active-power-priority regime, whose apparent rating may be below the export rating. The update maps `DerUpdate.inverter_capacity_va` onto the live `charger_capacity_va`, preserves SOC, degradation, rainflow, thermal state, connection state, and ready-by state, and returns whether anything changed. `Equipment::resolved_der` reports the live grid code, technology, priority, and resolved curves; `Equipment::inverter_capacity_va` reports the live apparent rating. Reactive authority changes and a home plug-in also refresh the checkpointed `q_source` to match the live authority whenever the inverter is reactive-online (including an online unity-power-factor zero); a genuine offline source stays zero, and the next step publishes the new authority, so a checkpoint taken immediately after the change restores cleanly.

**Internal telemetry**: `der1547_vv_q_pu` (the autonomous Volt-VAR request per unit of the apparent rating, IEEE injection-positive), `der1547_vw_limit_pu` (the Volt-Watt ceiling per unit of the active rating, IEEE injection-positive), and `q_source` (0 = none, including a unity displacement power factor, 1 = reactive_setpoint, 2 = power_factor, 3 = power_setpoint, 4 = volt_var) are declared on every EV as internal scope channels, so default exported output columns do not change.

**Checkpoint**: EV checkpoint version 12 persists the live `charger_capacity_va`, `inverter_priority_override`, reactive mode, `q_setpoint_var` and its source, `power_factor`, the reactive-online state, the published `q_source`, and the full `Option<Der1547ControllerSnapshot>` (profile, trip and frequency-droop state, and voltage-response filters). The live DER state is validated before any live field mutates on `load_state`, and a v11 blob is refused rather than migrated. `reactive_power_var`, V2L dispatch state, heater draw, and away intake are restored verbatim for the saved connection state. An off-home checkpoint serializes zero residential active/reactive output, V2L dispatch state, and `Off` mode without rewriting the live last-step outcome. Heater draw is zero while disconnected or before an away charger is commanded, and is preserved for a supplied away session, so an immediate checkpoint cannot restore an unsupplied heater load.

**Default runs are bit-identical**: with `power_factor=1.0` and no `volt_var` or `volt_watt` (outside the tripped-EV zero-VAR fix), pre-existing simulations produce identical real power, energy, and thermal results.

The EV declares `REACTIVE` core capability and `REACTIVE_SETPOINT | POWER_FACTOR_SETPOINT | INVERTER_PRIORITY_MODE` control capabilities. `CoreOutput.flows.reactive_power_var` is `Some(q)` (VAR) with signed Q matching the port.

For background on why and how other equipment handles reactive power, see [power-factor.md](./power-factor.md).

## Grid Outage Behaviour

Home charging (and battery preconditioning) stops when the home bus is
de-energized — the EVSE has no supply; away charging is off-site and
unaffected. V2L/V2G **discharge is never gated**: a discharging EV is a
source and islands the home (with a one-step lag). See
[outage-behavior.md](../outage-behavior.md).
