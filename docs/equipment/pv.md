# PV Equipment Model

[Back to Architecture](../architecture.md)

**Source**: `crates/hares-equipment/src/pv/`

The PV model supports multi-array systems with per-surface irradiance tracking, SAM-NOCT cell temperature, Kimber soiling, and full inverter reactive power control.

## DC Power Pipeline

```mermaid
graph TD
    WX["Weather<br/>(T_amb, wind, GHI/DNI/DHI, rainfall)"] --> SOIL["Soiling Model<br/>(Kimber)"]
    SOIL -->|"soiling_ratio"| POA["POA Irradiance<br/>(beam + diffuse + reflected) × soiling"]
    POA --> CELL["Cell Temperature<br/>(SAM-NOCT + wind correction)"]
    CELL --> DC["DC Power<br/>(SAM LUT or PVWatts)"]
    DC --> LOSS["System Losses<br/>(14% default)"]
    LOSS --> INV["Inverter<br/>(efficiency + clipping)"]
    INV --> CURT["Curtailment<br/>(% + absolute limit)"]
    CURT --> Q["Reactive Power<br/>(Q setpoint or static PF)"]
    Q --> PRIO["Inverter Priority<br/>(Watt/Var/Cpf)"]
    PRIO --> PORT["Electrical Port<br/>(negative = generation)"]
```

## Array Model

**Source**: `crates/hares-equipment/src/pv/config.rs`, `crates/hares-equipment/src/pv/array_config.rs`

A PV system is configured as either a single array or a list of arrays.
`PvConfig` uses `#[serde(deny_unknown_fields)]`, so an unknown key is a
deserialization error (there is no `array_count` / `array_0_*` dialect).

- **Single array**: the top-level fields `capacity_w` (SI), `tilt_deg`,
  `azimuth_deg`, `module_type`, `noct_c`, `array_type`, `sam_lut_path`, and an
  optional `attached_boundary_id`. `tilt_deg` must be within `[0, 90]` and
  `azimuth_deg` within `[0, 360)`; a missing orientation is reported as a
  `MissingInput`.
- **Multi-array**: the optional `arrays` list of `PvArraySpec` entries, each
  carrying its own `capacity_w`, `tilt_deg`, `azimuth_deg`, `module_type`,
  `noct_c`, `array_type`, `sam_lut_path`, and `attached_boundary_id`. When
  `arrays` is present and non-empty, the top-level `capacity_w` must equal the
  sum of the per-array capacities, and the other top-level singular array
  fields are ignored in favour of the per-array specs.
- Each array's (tilt, azimuth) quantized to a `surface_id` for irradiance lookup
- Module types: Standard (gamma=-0.0047/C), Premium (-0.0035), ThinFilm (-0.0020)

### Roof attachment

Assembly (`crates/hares-core/src/dwelling/mod.rs`, `attach_pv_to_roofs`)
attaches a single-array PV to the closest matching roof within 15 deg of
azimuth and 10 deg of tilt (an omnidirectional roof matches by tilt alone,
within 10 deg), unless the typed config or an override explicitly names
`attached_boundary_id` (an explicit `null` detaches it). Multi-array PVs
(`arrays.is_some()`, including a
single-element list) are never auto-attached; each `PvArraySpec` carries its own
`attached_boundary_id`.

Roster mutations (`add`, `remove`, `replace`, `clear`) rebuild the PV irradiance
surface suffix and reconcile roof coverage from the live roster only after
preflight succeeds (`crates/hares-core/src/dwelling/roster.rs`,
`reconcile_pv_environment`), leaving environment PV state unchanged on a
rejected mutation.

## Cell Temperature (SAM-NOCT)

```
T_cell = T_amb + (E_POA / 800) * (NOCT - 20) * (9.5 / (5.7 + 3.8 * wind_speed))
```

- Default NOCT = 45C for the default open-rack array type (configurable per array)
- At wind speed = 1.0 m/s, wind correction = 1.0 (baseline)
- Higher wind reduces cell temperature, increasing efficiency

## DC Power Calculation

**Sizing window**: `PvConfig::validate` accepts DC-to-AC ratios in
`[PV_DC_AC_RATIO_MIN, PV_DC_AC_RATIO_MAX]` = `[0.25, 2.5]`, spanning
AC-oversized microinverter starter arrays (e.g. 400 W DC / 800 W AC) through
DIN VDE V 0126-95:2025-12 plug-in solar systems (2,000 Wp / 800 VA = 2.50);
ratios outside fail closed. Ratios inside the window but outside the typical
band `[PV_DC_AC_RATIO_WARN_LOW, PV_DC_AC_RATIO_WARN_HIGH]` = `[0.8, 2.0]`
produce one structured init warning (drained through
`Dwelling::take_warnings`); the typical band itself is silent. Multi-array
systems are judged on the summed array capacity.

**PVWatts model** (no LUT), in W:
```
dc_w = capacity_w * (irradiance / 1000) * max(0, 1 + gamma * (T_cell - 25))
dc_w *= (1 - system_losses_fraction)
```

**SAM LUT model** (`pv/lut.rs`):
- 6-axis Parquet lookup table: (month, hour, GHI, DNI, DHI, temp_c) -> ac_kw
- 6D trilinear interpolation across 64 corners with fallback to nearest-neighbor
- Soiling applied as post-LUT derating

## Soiling Model (Kimber)

**Source**: `pv/soiling.rs`

- Rolling 24-hour rainfall accumulation with configurable cleaning threshold (default 6mm)
- Dry period: linear loss rate (default 0.0015/day)
- Grace period: 14 days post-rain where panel stays clean
- Maximum soiling cap: 30%
- Output: `soiling_ratio = 1 - soiling_loss`

## Inverter Priority Modes

The constructed default is **Watt** priority: real power is never curtailed
to hold vars. Battery and EV kVA clamps are active-power-priority by the
same contract, so a PV defaulting to Var priority would silently differ
from the rest of the DER fleet at the first apparent-power overload.

```mermaid
graph TD
    subgraph "Watt Priority"
        WP["Preserve P up to S_cap<br/>Reduce Q: q_max = sqrt(S² - P²)<br/>Enforce min PF"]
    end
    subgraph "Var Priority"
        VP["Preserve |Q|<br/>Reduce P: p_out = sqrt(S² - Q²)<br/>Enforce min PF ceiling"]
    end
    subgraph "Constant PF"
        CPF["Scale P and Q equally<br/>scale = S_cap / S_in<br/>Preserves power factor"]
    end
```

Min power factor enforcement (default 0.8) in Watt and Var modes: `|Q| <= |P| * tan(acos(min_pf))`

**Behavior at zero real power (P = 0)** - with the reactive request
overloading the inverter (within the rating every mode passes the
request unchanged), the modes disagree:

| Mode | Q at P = 0 |
|------|------------|
| Watt | Q falls to zero with P (the min-pf bound `|Q| <= |P|·tan(acos(min_pf))` is zero) |
| Var | Q falls to zero with P (the Q ceiling is proportional to P) |
| Constant PF | the request is scaled to the rating preserving the power factor: the full reactive output up to the apparent-power cap (full Q at zero P) |

## Control Signals

| Signal | Effect |
|--------|--------|
| `PowerLimit` | Caps AC output: `p_out = min(p, limit)` |
| `PowerSetpoint` | Treats `active_power_kw` as upper limit; optional Q setpoint |
| `CurtailmentPercent` | Fractional curtailment: `p *= (1 - fraction)` |
| `ReactiveSetpoint` | Sets Q directly (bypasses PF calculation) |
| `PowerFactorSetpoint` | Computes Q from P: `Q = P * tan(acos(pf))` |
| `InverterPriorityMode` | Switches between Watt/Var/Cpf |

Order of application: sum arrays -> curtailment % -> absolute limit -> reactive power -> inverter limits

## Reactive Power

PV supports full reactive control with unified sign convention per [power-factor.md](./power-factor.md): one signed bus Q used identically on port, CoreOutput, and telemetry (positive = absorbing vars, negative = supplying vars). A debug-build validator asserts all three channels agree on every step.

**Control precedence** (highest first):

1. `q_setpoint_kvar` (from `ReactiveSetpoint` or `PowerSetpoint.reactive_power_kvar`) — absolute override
2. PowerFactorSetpoint-updated `power_factor` — clears the `q_setpoint` override (`None`), future steps use updated pf
3. Baseline `PvConfig.power_factor` (default 1.0) — `Q = -|P_gen| · tan(acos(pf))` (generating PV at pf < 1 supplies vars to the bus, making bus Q negative)

**Sign convention**: The default pf=1.0 path produces Q=0 (unchanged from pre-PF behaviour). At pf < 1, the baseline produces negative bus Q because a generating inverter supplies vars. The `ReactiveSetpoint` passes through as-commanded with no sign flip.

**Inverter limits**: Apparent-power rating caps |Q| via inverter priority modes (Watt/Var/Constant PF). Min power factor enforcement (default 0.8).

### Control Signals (Reactive)

| Signal | Effect |
|--------|--------|
| `ReactiveSetpoint { kvar }` | Sets Q directly, bypasses PF calculation. Positive = absorbing |
| `PowerFactorSetpoint { power_factor }` | Updates `self.power_factor`, clears `q_setpoint_kvar` (`None`). Produces `Q = -\|P_gen\| · tan(acos(pf))` |
| `PowerSetpoint.reactive_power_kvar` | Sets `q_setpoint_kvar` as absolute override |
| `InverterPriorityMode` | Switches Watt/Var/Constant PF priority |

## Port Interactions

- **Electrical**: `active_power_kw = -final_p_kw` (generation = negative), `reactive_power_kvar = final_q_kvar` (signed, un-negated — matches CoreOutput and telemetry)
- No thermal or fuel ports

## Telemetry

| Field | Description |
|-------|-------------|
| `dc_power_kw` | Total DC before inverter/curtailment |
| `ac_power_kw` | Final AC output after all limits |
| `reactive_power_kvar` | Signed bus reactive power (positive = absorbing, negative = supplying). Same value on port, CoreOutput, and telemetry |
| `cell_temp_c` | Capacity-weighted mean cell temperature |
| `irradiance_w_m2` | Capacity-weighted mean POA irradiance |
| `curtailment_kw` | Power curtailed by PowerLimit |
| `inverter_clipping_kw` | Power lost to inverter AC capacity |
| `soiling_ratio` | Kimber model output (1.0 = clean) |

## Grid Outage Behaviour

IEEE 1547 anti-islanding: on a de-energized bus the grid-following inverter
trips — no AC export, no DC extraction, no vars. When the home is islanded
on a grid-forming source (battery/generator), the bus stays energized and PV
keeps producing. PV itself is never an island source. See
[outage-behavior.md](../outage-behavior.md).
