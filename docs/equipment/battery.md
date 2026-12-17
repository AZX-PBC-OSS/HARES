# Battery Equipment Model

[Back to Architecture](../architecture.md)

**Source**: `crates/hares-equipment/src/battery/`

The battery model implements a lithium-ion energy storage system with OCV-based electrical model, lumped thermal dynamics, and a three-mechanism electrochemical degradation model (Smith et al. 2017).

## OCV Model

**Source**: `battery/ocv.rs`

- 11-point Li-NMC OCV lookup table with linear interpolation (NREL SSC / OCHRE calibration)
- Cell voltages from 3.0V (SOC=0) to 4.19V (SOC=1)

### Terminal Voltage

Quadratic formula (OCHRE Battery.py approach):
```
V_terminal = V_oc/2 + sqrt((V_oc/2)^2 + P_dc * R)
```

- Positive DC power = charging, negative = discharging
- When discriminant < 0, power clamped to `P_max = V_oc^2 / (4R)`
- Pack resistance: `R_pack = (R_cell * n_series) / n_parallel` (default R_cell = 0.005 ohm)
- Inverter efficiency: 0.97 default (applied to AC-DC conversion both directions)
- **Reactive control**: supports `ReactiveSetpoint`, `PowerFactorSetpoint`, and `PowerSetpoint.reactive_power_var` per [power-factor.md](./power-factor.md). kVA clamp with active-power priority: `|Q| ≤ sqrt(max(0, S² − P²))`. Config fields (SI): `power_factor` (default 1.0), `inverter_capacity_va` (default `inverter_ac_limit_w` for a hybrid, otherwise `max(max_charge_w, max_discharge_w)`)

## SOC Tracking

Direct Coulomb counting (the pack's stored energy is joules):
```
SOC_new = SOC_old + (effective_dc_power_w * dt_s) / capacity_j
```

- The terminal-voltage model accounts for ohmic losses in its power balance; they are not subtracted a second time from effective power
- SOC bounded to [min_soc, max_soc] hardware limits (default 0.15-0.95)
- Self-discharge: optional absolute SOC loss per second (default 0%/day)

## Thermal Model

First-order lumped capacity:
```
dT/dt = (Q_in - Q_loss) / C_thermal
```

Where:
- `Q_in = ohmic_loss_w + heater_power_w`
- `Q_loss = UA * (T_cell - T_ambient)`
- `C_thermal` = 90,000 J/K default, `UA` = 5.0 W/K default

### Temperature Derating

- Below `min_discharge_temp_c` (-20C): discharge blocked
- Below `min_charge_temp_c` (0C): charging blocked (lithium plating hazard)
- Below `full_power_temp_c` (10C): linear power derating
- Cell heater: optional resistive pad (default disabled), activates below threshold

## Degradation Model (Smith et al. 2017)

**Source**: `battery/degradation.rs`. Constants verified against both the
NREL preprint (NREL/CP-5400-67102) and NREL's own implementation of the
paper (SSC `lib_battery_lifetime_nmc.{h,cpp}`).

Two capacity-limiting branches, updated daily, with usable capacity =
min(QLi, Qneg) per the paper's Eq. 1:

### Li branch, Mechanism 1: Calendar/SEI Growth (sqrt-of-time)

- Solid-electrolyte-interface layer growth on anode
- Arrhenius temperature dependence: `EA_B1 = 35,392 J/mol`
- Tafel voltage correction at graphite anode potential (`α_b1 = −1`)
- DOD power-law coupling: `exp(gamma * dod_max^beta)`

### Li branch, Mechanism 2: Cycle-Induced Lithium Loss

- Rainflow cycle counting (ASTM E1049-85 three-point method)
- Daily increment: `dq_li2 = b2_ref * b2_accum * sqrt(sum_squared_dod)`
- Arrhenius dependence: `EA_B2 = -42,800 J/mol` (faster degradation at lower temperatures)

### Li branch, Mechanism 3: Break-In Li Loss at BOL

- A positive loss relaxing toward the b3 integral:
  `dq_li3 = (b3_accum - q_li3) / tau_b3` with `b3,ref = +2.805e-2`,
  `θ = +0.135` (DOD coupling), `tau_b3 = 5.0 days`

### Negative-Electrode Branch (Eq. 8-11)

- Site capacity lost per cycle, inversely proportional to remaining sites
- DOD-weighted with `β_c2 = 4.54`; rate `c2,ref = 5.226e-5 Ah/cycle`,
  `EA_c2 = -48,260 J/mol`; initial sites `c0,ref = 75.675 Ah`

### Capacity Fade

```
q_li_rel = d0_rel * (B0 - q_li1 - q_li2 - q_li3)      # B0 = 1.07
q_neg_rel = (c0_ref / Ah_ref) * (1 - dq_neg)
capacity_fade = 1.0 - min(q_li_rel, q_neg_rel)
```

BOL usable capacity sits ≈ +0.9 % above nameplate (the b0 = 1.07 Li
intercept capped by the negative-electrode branch) and decays from there.

### Reversible Temperature Scaling

The temperature dependence of d0 (Eq. 3) is NOT baked into the fade: the
stationary Battery applies it as its separate `CapacityDerateModel`
(Arrhenius, `d0,ref = 1.001`, `EA,d0,1 = 4126`, `EA,d0,2 = 9.752e6 J/mol`),
so the fade and the derate each apply exactly once.

## Control Modes

### Declaring a Control

A non-bypass HPXML battery must have a declared control: HPXML has no
battery-control element, and OCHRE resolves a battery's control per step
from a control signal or its schedule (`Equipment/Generator.py:27`,
`Equipment/Battery.py:205`), never from HPXML. A non-bypass battery built
without a declared control would silently take the `Manual` default, seed no
management actor, and idle for the whole run while looking configured, so
dwelling assembly fails with a construction error naming the battery and
the input document when neither route below declares one.

An inline bypass UPS (`bypass_mode = true`) is the exception: its control
may be omitted or `Manual`, while automatic `bms_mode` values and automatic
external `BatteryManagement` actors are rejected. Its live-input path must
remain pass-through rather than discharging the pack under an automatic
controller. While bypass is active (live AC input), manual charge-direction
commands are honored: a non-negative `PowerSetpoint` acts as an upper bound on
bypass recharge power (including `0.0 W` to pause recharge), and a
charge-direction `SOCTarget` (`target_soc >= soc`) sets the effective SOC
ceiling so recharge stops at `target_soc` rather than charging past it to
`soc_target_max`. Discharge-direction commands (a negative `PowerSetpoint` or
a `SOCTarget` below current SOC) fail closed with a control error while bypass
is active.

The two ways to declare a non-bypass control:

1. **The battery override's `bms_mode`**, on the dwelling config's
   equipment override map (`overrides={"Battery": {"bms_mode": ...}}` in
   Python). Accepted spellings: a bare variant identifier (`"Manual"`),
   the legacy double-encoded JSON text (`'"Manual"'`), a
   `{"SelfConsumption": {...}}` object serialised to a string, or the
   typed object itself. `Manual` declared explicitly is a declared
   control: the battery follows commands, as a gym or co-simulation
   drives it.
2. **A registered `BatteryManagement` actor targeting the battery**,
   added to the built dwelling (`add_actor_by_name("BatteryManagement",
   name, {"target": "Battery", ...})`).

```mermaid
graph TD
    PS["PowerSetpoint<br/>(Priority 1)"] -->|"direct AC target"| CLAMP["Power Clamping"]
    SOC["SOCTarget<br/>(Priority 2)"] -->|"proportional controller"| CLAMP
    SC["SelfConsumption<br/>(Priority 3)"] -->|"PV follow + load offset"| CLAMP
    CLAMP -->|"hardware + grid limits"| OUT["Actual Power"]
```

| Signal | Effect |
|--------|--------|
| `PowerSetpoint` | Direct AC power target (W). Clears SOCTarget and SelfConsumption |
| `SOCTarget` | Proportional controller: the commanded power `= error * capacity / dt`. Clears PowerSetpoint |
| `SelfConsumption` | Charge from PV surplus, discharge to offset load. `solar_only_charging` flag prevents grid charging |
| `GridConnect` | Enable/disable grid power flow |

`PowerSetpoint.min_soc` and `PowerSetpoint.max_soc` optionally narrow the
operating SOC window against the pack's hardware limits. Supplied bounds must
be finite, lie in `[0, 1]`, and remain ordered after hardware narrowing. When
both fields are `None`, the prior operating window is preserved.

**Capabilities declared**: `POWER_SETPOINT | SOC_TARGET | GRID_CONNECT | SELF_CONSUMPTION | POWER_LIMIT | DEMAND_RESPONSE | REACTIVE_SETPOINT | POWER_FACTOR_SETPOINT`

### Import/Export Limits

- `import_limit_w`: max charge power from grid (optional, W)
- `export_limit_w`: max discharge power to grid (optional, W)
- Enforced as hard minimum with hardware limits (tightest wins)
- With a configured charging-curve LUT, its temperature axis IS the
  temperature-dependent charge capability — the capacity derate is not
  multiplied on top (one physical effect, applied once; the same rule as the
  EV's charging model). The `min_charge_temp_c` plating cutoff applies
  unconditionally in `step` regardless.
- The LUT's c-rate axis is computed over `capacity_kwh_nominal` (the
  SOH-adjusted, temperature-independent rating) through the shared
  `pack_electrical::charging_lut_c_rate` home — the same divisor rule as the
  EV's charging model, so the siblings cannot diverge: temperature and
  degradation enter the lookup only through the LUT's own axes, never
  through the divisor.

## DC-Coupled Hybrid PV

A battery may carry a DC-coupled PV array behind its own AC inverter by
setting the optional `dc_pv` block (a DC-only subset of the PV config: array
geometry, module, losses, soiling, shading, incidence-angle and bifacial
fields, with the AC-only PV fields rejected at parse time). A `dc_pv` block
requires a positive `inverter_ac_limit_w` (the shared inverter's AC active
power ceiling) and rejects `inverter_ac_limit_w` / `dc_dc_efficiency` when
`dc_pv` is absent.

Efficiency semantics, with no double counting:

- `dc_dc_efficiency` (default `0.99`, the NREL SAM DC-coupled default; set
  `0.98` to reproduce DiOrio, Freeman, & Blair 2018 Table 1) applies strictly
  to PV DC to battery cell charging.
- `charge_efficiency` / `discharge_efficiency` remain the complete AC-bus to
  cell and cell to AC-bus paths.
- `inverter_efficiency` (default `0.97`) applies strictly to PV DC to shared
  AC-bus inversion, and doubles as the default one-way charge/discharge
  efficiency.
- `inverter_capacity_va` defaults to `inverter_ac_limit_w`.

Each step runs a single-commit DC-bus ladder: PV DC first serves the local AC
load, then charges the pack through the DC/DC converter (recovering DC above
the inverter's AC ceiling instead of clipping it), then the pack serves any
residual load, and finally the surplus exports. When grid charging is needed
the net one-way rule routes every PV DC watt into the pack and the grid
serves the load, so the inverter never inverts and rectifies at the same time.
The IEEE 1547 layer's per-unit base is `inverter_ac_limit_w`. On a utility
outage a grid-following (`grid_forming = false`) hybrid ceases AC, vars and DC
extraction on every outage step, even when another source energizes the
island.

### Declaring a Hybrid in Python

`Battery(dc_pv={...}, inverter_ac_limit_w=..., dc_dc_efficiency=...,
 grid_forming=..., bms_mode=..., grid_export_rule=...)` configures the same
hybrid behind the battery's shared inverter. The nested `dc_pv` dict carries
only the DC-side fields (`capacity_w`, geometry, `shading`, `iam`, `bifacial`,
`soiling`, `arrays`); an AC-only key such as `inverter_model` or
`export_limit_w` is rejected at `Battery(...)`. The block requires a positive
`inverter_ac_limit_w` and rejects it (and `dc_dc_efficiency`) on an AC-coupled
battery. `Battery.dc_pv` returns a fresh copy each read, so mutating it cannot
change the equipment, and `Battery.bms_mode` accepts a bare variant identifier
(`"Manual"`) or a typed mode object.

A site-level export ceiling is declared on the grid service:
`SimulationConfig(grid=GridServiceConfig(site_export_limit_w=0.0))` enforces
strict zero export across the whole premise, and a finite value caps net
export. A DC-coupled hybrid (or any declared site limit) runs the coordinated
load-first pipeline, so the pack charges from the shared DC bus while the
site limit is enforced.

## Port Interactions

```mermaid
graph LR
    BAT["Battery"]
    BAT -->|"actual_w + standby + heater"| EL["Electrical Port<br/>(+ = charging, - = discharging)"]
    BAT -->|"ohmic_loss_w only"| TH["Thermal Port<br/>(Zone, if configured)"]
```

- **Electrical**: `active_power_kw (W) = actual_power + standby (5 W) + heater`, all W. Reactive per [power-factor.md](./power-factor.md): control-precedence then baseline pf, kVA-clamped
- **Deliberate physics — inverter-side vs port-side P**: the baseline reactive power and the kVA clamp use the *inverter-side* `actual_power_w` (AC charge/discharge power through the inverter), while the electrical-port P additionally includes standby electronics and the cell heater. Standby and heater draws are not inverter throughput, so whenever they are nonzero the *port-level* ratio Q/P deviates slightly from `tan(acos(pf))`. This is intentional, not drift — the inverter holds the displacement power factor only on the power it converts
- **Thermal**: only I^2R ohmic losses to zone (heater energy enters cell thermal mass first, couples via UA; no double-counting)
- **Category**: `ThermalCategory::InternalGain`

## Telemetry

| Field | Unit | Description |
|-------|------|-------------|
| `soc` | 0-1 | State of charge |
| `active_power_kw` | W | Grid-side power (+ = consuming). The key keeps its kW reporting spelling; the value is W (SI) |
| `ohmic_loss_w` | W | I^2R dissipation |
| `standby_power_w` | W | BMS/inverter idle draw |
| `cell_temp_c` | C | Cell pack temperature |
| `heater_power_w` | W | Resistive heater power |
| `discharge_derate` | 0-1 | Temperature derating factor |
| `cycle_count` | - | Equivalent full cycles (rainflow) |
| `capacity_fade_pct` | 0-100 (percent) | Capacity degradation percentage |
| `reactive_power_kvar` | var | Signed bus reactive power (positive = absorbing). The key keeps its kvar reporting spelling; the value is VAR (SI) |

A hybrid battery additionally declares the PV channels it reuses
(`dc_power_kw`, `inverter_clipping_kw`, `curtailment_kw`, `irradiance_w_m2`,
`soiling_ratio`, `shading_factor`, plus `iam_factor` / `rear_irradiance_w_m2`
when an array has an active incidence-angle or bifacial model) with the exact
declarations a standalone PV uses, so the two can coexist in one catalogue.
It also declares the internal DC-bus channels `dc_available_kw`,
`clipping_recovery_dc_kw`, `battery_withhold_kw`, `pv_to_load_kw`,
`pv_to_battery_dc_kw`, `pv_to_grid_kw`, `battery_to_load_kw`,
`battery_to_grid_kw` and `grid_to_battery_kw`. The battery's own `cell_temp_c`
is never overwritten with the PV module temperature.

A bypass UPS (`bypass_mode = true`) additionally declares `bypass_active`
(0/1) and `pass_through_power_kw` (W, the downstream load it passes through
this step, zero while islanded). A non-bypass battery registers neither, so
the channels never appear on a legacy battery.

## Grid Outage Behaviour

The battery is the canonical island source: when the utility voltage is 0.0
and the battery is grid-connected, grid-forming (`grid_forming` config flag,
default true — set false for grid-following-only inverters), and
dischargeable (SOC above its floor, temperature/DR permitting), it holds the
home bus at nominal and serves the loads
(`Equipment::island_source_available`). On a *dead* bus (battery
empty/cold/disconnected) charging, standby electronics, the cell heater, and
vars are all gated.

The declared `island_transfer` controls how the inverter transfers onto the
island: `StepLag` (the default) keeps the documented one-step formation lag,
while `Immediate { switchover_ms }` forms the island on the outage's first
step after the declared delay, energizing the backed buses for
`1 - switchover_ms / dt` of that step. The delay must be finite, non-negative,
and complete within one timestep, checked fail-closed at dwelling assembly.

While **islanded** (utility out, bus energized) charging is clamped to the
visible on-site generation surplus: there is no grid to import from, so an
explicit `PowerSetpoint` charge command beyond the PV/generator surplus is
curtailed to that surplus; self-consumption charging is unaffected (it
already charges only from surplus). An inline bypass UPS (`bypass_mode = true`)
is the exception: while its AC input bus is energized it passes its
downstream load through with no pack discharge, and its outage recharge is
bounded by the upstream island source's measured capability as well as the
on-site generation surplus, so a whole-home source can supply it in the same
step. Discharge is never clamped by the island
state: downstream (thermal-stage) loads step after the battery, and any
residual island imbalance is reported as `island_unserved_w` /
`island_excess_w` in `DwellingTelemetry`. See
[outage-behavior.md](../outage-behavior.md).
