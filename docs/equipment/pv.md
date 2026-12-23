# PV Equipment Model

[Back to Architecture](../architecture.md)

**Source**: `crates/hares-equipment/src/pv/`

The PV model supports multi-array systems with per-surface irradiance tracking, SAM-NOCT cell temperature, Kimber soiling, and full inverter reactive power control.

## HPXML PV Defaults

**Source**: `crates/hares-input/src/hpxml/resolve_der.rs`

HPXML resolution applies the OpenStudio-HPXML / EnergyPlus PVWatts defaults to every `<PVSystem>` and its linked `<Inverter>`.
These defaults are resolver policy and leave the direct `PvConfig`, `DcPvConfig`, and Python `PV(...)` defaults
unchanged.

| Setting | HPXML `<PVSystem>` | Direct Rust and Python API |
|---------|--------------------|----------------------------|
| Mount and array type | `<Location>roof</Location>` or an omitted `<Location>` maps to `array_type: "RoofMounted"` (derived NOCT 49 C); `ground` or `other` maps to `array_type: "OpenRack"` (derived NOCT 45 C). `noct_c` stays unset. | `mount_location: "roof"`; `array_type` and `noct_c` unset, so the open-rack 45 C NOCT applies. |
| Optical IAM | Active `iam: {"model": "physical", "n": 1.526, "k_per_m": 4.0, "thickness_m": 0.002}` for Standard, ThinFilm, or omitted `<ModuleType>`, and `n: 1.3` for Premium. | `iam` unset, so no incidence-angle attenuation runs unless configured. |
| Inverter model | `inverter_model: {"model": "pv_watts", "nominal_efficiency": <efficiency>, "dc_ac_ratio": 1.10}` and `inverter_efficiency` unset for a resolved efficiency at or below 0.995 (the omitted `<InverterEfficiency>` default is 0.96). | `inverter_model` and `inverter_efficiency` unset, so the scalar 0.96 efficiency path applies. |
| Inverter AC rating | `inverter_capacity_w` is `<Inverter><MaxPowerOutput>` when present, else unset; on the PVWatts path, an unset rating derives `capacity_w / 1.10` at initialization. | `inverter_capacity_w` unset, which defaults to the 1:1 DC/AC rating. |

OpenStudio-HPXML branches only on roof versus ground, so HPXML `other` takes the open-rack mapping as well.

An explicit `<InverterEfficiency>` in `(0.995, 1.0]` cannot be represented by the PVWatts part-load curve,
because the curve is bounded at 0.995 to keep peak efficiency at or below unity (First Law). The resolver
therefore emits the flat scalar `inverter_efficiency` with `inverter_model` unset and adds a structured
`hpxml` warning naming the PV system and explaining the fallback. Without an explicit `<MaxPowerOutput>`,
this scalar path derives the 1:1 DC/AC rating rather than the PVWatts 1.10 rating. An unparseable or
non-finite value, a value at or below 0.0, or a value above 1.0 fails resolution with an `InvalidField`
naming the inverter element.

Because the HPXML resolver leaves `inverter_capacity_w` unset when `<MaxPowerOutput>` is absent, dwelling-level
typed overrides stay consistent: overriding `capacity_w` rescales the derived `pv_watts` AC rating, an explicit
`inverter_capacity_w` or `inverter_model` override replaces the resolver defaults, and an `iam` override
replaces the physical modifier (including `{"model": "none"}` to disable attenuation).

## DC Power Pipeline

```mermaid
graph TD
    WX["Weather<br/>(T_amb, wind, GHI/DNI/DHI, rainfall)"] --> SOIL["Soiling Model<br/>(Kimber, front only)"]
    SOIL -->|"soiling_ratio"| POA["POA Irradiance<br/>(beam + diffuse + reflected)"]
    POA --> IAM["Incidence-Angle Modifier<br/>(per array)"]
    IAM --> BIF["Bifacial Coupling<br/>G_elec = G_front + bf × G_rear"]
    BIF --> CELL["Cell Temperature<br/>(SAM-NOCT on G_thermal)"]
    CELL --> DC["DC Power<br/>(SAM LUT or PVWatts)"]
    DC --> LOSS["System Losses<br/>(14% default)"]
    LOSS --> INV["Inverter<br/>(scalar or part-load model + clipping)"]
    INV --> CURT["Curtailment<br/>(% + power_limit_w + export_limit_w)"]
    CURT --> DER["IEEE 1547<br/>(trip + frequency droop)"]
    DER --> Q["Reactive Power<br/>(Q setpoint or static PF)"]
    Q --> PRIO["Inverter Priority<br/>(Watt/Var/Cpf)"]
    PRIO --> PORT["Electrical Port<br/>(negative = generation)"]
```

## Array Model

**Source**: `crates/hares-equipment/src/pv/config.rs`, `crates/hares-equipment/src/pv/array_config.rs`

A PV system is configured as either a single array or a list of arrays.
`PvConfig` uses `#[serde(deny_unknown_fields)]`, so an unknown key is a
deserialization error (there is no `array_count` / `array_0_*` dialect).

- **Single array**: the top-level fields `capacity_w` (SI), `tilt_deg`,
  `azimuth_deg`, `mount_location`, `module_type`, `noct_c`, `array_type`,
  `sam_lut_path`, and an optional `attached_boundary_id`. `tilt_deg` must be
  within `[0, 90]` and `azimuth_deg` within `[0, 360)`; a missing orientation
  is reported as a `MissingInput`.
- **Multi-array**: the optional `arrays` list of `PvArraySpec` entries, each
  carrying its own `capacity_w`, `tilt_deg`, `azimuth_deg`, `module_type`,
  `noct_c`, `array_type`, `sam_lut_path`, and `attached_boundary_id`. When
  `arrays` is present and non-empty, the top-level `capacity_w` must equal the
  sum of the per-array capacities, and the other top-level singular array
  fields are ignored in favour of the per-array specs.
- The optional `shading` block configures typed shading at the system level;
  each `PvArraySpec` may override it (see [Shading](#shading)).
- The optional `iam` and `bifacial` blocks configure the optical
  incidence-angle modifier and the rear-irradiance model at the system level;
  each `PvArraySpec` may override either one, and a per-array `model: "none"`
  opts that array out of the system-level fallback (see
  [Optical Incidence-Angle Modifier](#optical-incidence-angle-modifier-iam) and
  [Bifacial Rear Irradiance](#bifacial-rear-irradiance)).
- The optional `inverter_model` and `export_limit_w` fields configure the
  aggregate part-load conversion and the device-terminal AC export ceiling
  (see [Part-Load Inverter Model](#part-load-inverter-model) and
  [Device Export Cap](#device-export-cap)).
- Each array's (tilt, azimuth) quantized to a `surface_id` for irradiance lookup
- Module types: Standard (gamma=-0.0047/C), Premium (-0.0035), ThinFilm (-0.0020)

### Mount location and roof attachment

The top-level `mount_location` is `roof` by default, or `ground` or `other`.
HPXML reads the same values from `PVSystem/Location`, defaulting an omitted
element to `roof` and rejecting any other value. Ground and other mounts stay
detached without an attachment warning. Pairing either with an explicit roof
attachment is a configuration error; set the mount to `roof` or clear the
attachment with `attached_boundary_id: null`.

For a roof-mounted single-array PV, assembly
(`crates/hares-core/src/dwelling/mod.rs`, `attach_pv_to_roofs`) considers roofs
within 15 deg of azimuth and 10 deg of tilt. An omnidirectional roof, a flat
roof, or a flat array (tilt at or below `1e-6` deg) matches independently of
azimuth. Among roofs tied on the smallest summed orientation difference, the
array attaches to the one with the largest remaining area. Explicit
attachments reserve their collector area first, and automatic placement runs
largest capacity first. A present `attached_boundary_id` in the typed config
takes control of the binding. An override that names the field also takes
control, including an explicit `null`, which detaches the array.
Unattached-array warnings follow declaration order.

Multi-array PVs (`arrays.is_some()`, including a single-element list) are never
auto-attached; each `PvArraySpec` carries its own `attached_boundary_id`.

Roster mutations (`add`, `remove`, `replace`, `clear`) rebuild the PV irradiance
surface suffix and reconcile roof coverage from the live roster only after
preflight succeeds (`crates/hares-core/src/dwelling/roster.rs`,
`reconcile_pv_environment`), leaving environment PV state unchanged on a
rejected mutation.

## Cell Temperature (SAM-NOCT)

```
T_cell = T_amb + (E_POA / 800) * (NOCT - 20) * (9.5 / (5.7 + 3.8 * wind_speed))
```

- Default NOCT = 45C for the default open-rack array type (configurable per array); HPXML roof arrays resolve `RoofMounted` (49C) and ground or other mounts resolve `OpenRack` (45C) as described in [HPXML PV Defaults](#hpxml-pv-defaults)
- At wind speed = 1.0 m/s, wind correction = 1.0 (baseline)
- Higher wind reduces cell temperature, increasing efficiency
- The expression is steady-state SAM-NOCT. PVWatts's transient cell-temperature filter is not modeled; that residual and the HPXML defaults above are recorded in [PHYSICS_DECISIONS.md](../PHYSICS_DECISIONS.md) and D-058 in [DIVERGENCES.md](../alignment/DIVERGENCES.md).

## DC Power Calculation

**Sizing window**: `PvConfig::validate` accepts DC-to-AC ratios in
`[PV_DC_AC_RATIO_MIN, PV_DC_AC_RATIO_MAX]` = `[0.25, 2.5]`, spanning
AC-oversized microinverter starter arrays (e.g. 400 W DC / 800 W AC) through
DIN VDE V 0126-95:2025-12 plug-in solar systems (2,000 Wp / 800 VA = 2.50);
ratios outside fail closed. A ratio inside the window but in `[0.25, 0.8)`
or `(2.0, 2.5]` (outside the typical band `[PV_DC_AC_RATIO_WARN_LOW,
PV_DC_AC_RATIO_WARN_HIGH]` = `[0.8, 2.0]`) produces one structured init
warning (drained through `Dwelling::take_warnings`); the typical band itself
is silent. Multi-array systems are judged on the summed array capacity.

**PVWatts shading allowance**: the PVWatts system-loss default (0.14)
includes a 3% static shading allowance alongside its 2% soiling component.
HARES subtracts the static soiling component when the Kimber model is active
(see [Soiling Model](#soiling-model-kimber)) but deliberately does not
subtract the 3% shading allowance when a `shading` block is configured:
doing so would make a configured shading model reduce losses for low loss
fractions, breaking monotonicity. A configured shading model is therefore
additional to whatever `system_losses_fraction` already carries.

**PVWatts model** (no LUT), in W:
```
dc_w = capacity_w * (irradiance / 1000) * max(0, 1 + gamma * (T_cell - 25))
dc_w *= (1 - system_losses_fraction)
```

**SAM LUT model** (`pv/lut.rs`):
- 6-axis Parquet lookup table: (solar_zenith_deg, solar_azimuth_deg, GHI, DNI, DHI, temp_c) -> ac_kw
- 6D multilinear interpolation across 64 corners with fallback to nearest-neighbor
- Soiling and the effective POA shading ratio applied as a DC-side derating after LUT interpolation

## Soiling Model (Kimber)

**Source**: `pv/soiling.rs`

- Rolling 24-hour rainfall accumulation with configurable cleaning threshold (default 6mm)
- Dry period: linear loss rate (default 0.0015/day)
- Grace period: 14 days post-rain where panel stays clean
- Maximum soiling cap: 30%
- Output: `soiling_ratio = 1 - soiling_loss`

## Shading

**Source**: `crates/hares-equipment/src/pv/shading.rs`

Shading is configured with a typed `shading` block on `PvConfig`
(system-level fallback) or on each `PvArraySpec` (per-array override). A
per-array `shading` with `model: "none"` explicitly opts that array out of
the system-level fallback, so one array can stay unshaded while the rest
inherit the system model. Every variant is internally tagged by `model` and
validated at the boundary: an unknown key or an out-of-range value fails
(`ValueError` from `PV(...)` in Python, an equipment error from a typed
config).

| `model` | Fields | Effect |
|---------|--------|--------|
| `none` | none | Unshaded. Identical to omitting `shading`. |
| `fixed` | `annual_fraction` in `[0, 1]` | One scalar loss applied to beam, sky diffuse and ground-reflected irradiance. |
| `monthly` | `fractions` (exactly 12, each in `[0, 1]`, Jan through Dec) | One scalar loss per month, applied to all three components. |
| `obstruction` | `azimuth_deg` in `[0, 360)`, `elevation_deg` in `[0, 90]`, `width_deg` in `[0, 360]`, optional `sky_view_factor` / `ground_view_factor` | The beam is blocked while the sun is within `width_deg` / 2 of the center azimuth (a total `width_deg` span) and below `elevation_deg`. |
| `horizon` | `points` (non-empty, strictly ascending `(azimuth_deg, elevation_deg)`), optional `sky_view_factor` / `ground_view_factor` | The beam is blocked while the sun is below the interpolated horizon line (wrapping north). A single point is a constant horizon. |

Horizon points may be Python lists or tuples:

```python
PV(
    "Roof PV",
    capacity_w=6000.0,
    tilt=26.0,
    azimuth=180.0,
    shading={"model": "horizon", "points": [(90.0, 20.0), (180.0, 30.0)]},
)
```

### Beam, sky diffuse and ground-reflected separation

The geometric variants separate the three irradiance components instead of
scaling their sum:

- **Direct beam** is multiplied by `1.0` or `0.0`: the sun is either blocked
  or not. A sub-horizon sun produces no beam, so a negative altitude is not
  reported as blocked.
- **Sky diffuse** is multiplied by the tilted-plane isotropic view ratio
  `R_iso` (Dozier & Frew 1990, Eq. (7b), also Liu & Jordan 1960), computed
  once per array at initialisation by 360-point midpoint quadrature over the
  horizon. `R_iso` is the fraction of the unobstructed tilted-plane sky view
  that remains above the horizon; a horizontal plane under a uniform 30 deg
  horizon gives `cos^2(30 deg) = 0.75`. HARES scales its aggregate Perez
  diffuse by this single isotropic ratio, matching SAM PVWatts v7
  (`cmod_pvwattsv7.cpp:921-927`) rather than splitting the circumsolar and
  horizon-brightening components.
- **Ground-reflected** is multiplied by the ground view factor (default
  `1.0`, the full ground hemisphere).

`sky_view_factor` and `ground_view_factor` override the derived values (each
in `[0, 1]`); an explicit `sky_view_factor` skips the quadrature. `fixed`
and `monthly` keep the lumped scalar fast path: all three components scale by
the same `1 - fraction`.

The per-array POA-weighted effective ratio scales the SAM LUT DC output and
is reported as the capacity-weighted `shading_factor` telemetry (see
[Telemetry](#telemetry)). Unshaded arrays keep the pre-shading expression
bitwise identical.

## Optical Incidence-Angle Modifier (IAM)

**Source**: `crates/hares-equipment/src/pv/iam.rs`

An `iam` block scales the beam, sky-diffuse and ground-reflected irradiance a
module's cover reflects away at oblique incidence. The block is internally
tagged by `model` and validated at the boundary (a `ValueError` from `PV(...)`
in Python, an equipment error from a typed config); an unknown key or an
out-of-range value fails there rather than at simulation time.

| `model` | Fields | Effect |
|---------|--------|--------|
| `none` | none | No modifier. Identical to omitting `iam`. |
| `martin_ruiz` | optional `a_r` (default 0.16, c-Si glass) | Martin & Ruiz (2001/2013) closed-form beam, diffuse and ground fit, with a singularity-safe Taylor expansion near `beta = 0` and `beta = pi`. |
| `physical` | optional `n` (1.526), `k_per_m` (4.0), `thickness_m` (0.002) | De Soto, Klein & Beckman (2006) unpolarized Fresnel plus Beer-Lambert transmittance, paired with the Brandemuehl & Beckman (1980) effective diffuse and ground incidence angles. |
| `tabulated` | `points` (strictly ascending `(aoi_deg, iam)` pairs in `[0, 90]` / `[0, 1]`, at least two) | Linear interpolation of a measured beam curve; the diffuse and ground components use the same Brandemuehl & Beckman effective angles. |

HPXML `<PVSystem>` entries default to the `physical` model as described in
[HPXML PV Defaults](#hpxml-pv-defaults). The model is precomputed once at
`init_typed`; `PV::step` evaluates it with no heap allocation. A downward-facing rear plane (`tilt_deg > 90`) evaluates the
diffuse and ground effective angles at the supplementary tilt with the sky and
ground roles swapped. When any array carries an active modifier, the
capacity-weighted `iam_factor` telemetry is published; without one the channel
is not declared. A system-level `iam` applies to every array that does not
carry its own; a per-array `model: "none"` opts a single array out.

## Part-Load Inverter Model

**Source**: `crates/hares-equipment/src/pv/inverter.rs`

Without an `inverter_model`, each array's DC output is multiplied by the
scalar `inverter_efficiency` (default 0.96), and the resulting AC outputs are
summed, preserving the legacy per-array arithmetic. An `inverter_model`
replaces that scalar with a part-load curve resolved once at `init_typed`
against the effective inverter capacity, which is the single source of the
rated AC power `P_ac0`: the explicit `inverter_capacity_w`, else the array's
DC capacity divided by the `pv_watts` `dc_ac_ratio`, else the DC capacity at
the 1:1 DC/AC default.

| `model` | Fields | Effect |
|---------|--------|--------|
| `sandia` | `p_dc0_w`, `p_s0_w`, optional `c0_per_w` (default 0.0) | Nominal-voltage Sandia Inverter Performance Model (King et al. 2007, SAND2007-5036). Requires an explicit `inverter_capacity_w` for `P_ac0`. |
| `tabulated` | `points` (ascending `(load_fraction, efficiency)` pairs ending at 1.0), optional `p_s0_w` (0.0), optional `p_dc_rated_w` (derived from `P_ac0 / eta(1.0)`) | Piecewise-linear efficiency keyed on the normalized DC load `P_dc / P_dc_rated`. Requires an explicit `inverter_capacity_w` for `P_ac0`. |
| `pv_watts` | optional `nominal_efficiency` (default 0.96, valid `(0, 0.995]`), optional `dc_ac_ratio` (default 1.10, valid `[0.25, 2.5]`) | NREL PVWatts part-load efficiency curve `eta = (A * plr + B / plr + C) * nominal_efficiency / eta_ref` with `A = -0.0162`, `B = -0.0059`, `C = 0.9858`, `eta_ref = 0.9637`. When `inverter_capacity_w` is omitted the AC rating is total DC capacity divided by `dc_ac_ratio`; an explicit `inverter_capacity_w` wins and `dc_ac_ratio` is only a validated sizing default. |

The `pv_watts` curve is lowered algebraically at init into the existing Sandia
quadratic (its onset `P_s0 = r0 * P_dc0`, where `P_dc0 = P_ac0 /
nominal_efficiency` and `r0` is the curve's zero-load efficiency root, and
its curvature `C0 = (nominal_efficiency / eta_ref) * A / P_dc0`), so runtime
evaluation adds no curve variant or branch and `dc_from_ac` stays an exact
allocation-free inverse. `nominal_efficiency` is bounded at 0.995 to keep the
curve's peak efficiency at or below unity (First Law). Delivered AC matches
the EnergyPlus/NREL PVWatts inverter equation for `plr` in `[0, 1.5]`,
including dark operation at or below `P_s0` and clipping at `P_ac0` above
`P_dc0`. Within that range, the raw Sandia extension above `P_dc0` continues
linearly so a concave curvature never bends the unclipped curve downward.

An `inverter_model` is mutually exclusive with `inverter_efficiency`; a curve
that is not strictly increasing or that violates the first law (`eta <= 1`) is
rejected at the boundary. The model converts the summed array DC once, so
unequal-capacity arrays share one conversion. `INVERTER_EFFICIENCY` then
reports the realised ratio `final_p_w / total_dc_power_w` (or `0.0` when the
DC input is zero) instead of the scalar constant. `dc_from_ac` is the exact
analytical inverse used when a `der_1547` frequency droop curtails the AC
reference.

### Night tare

The model's self-consumption onset `P_s0` is where the AC output first rises
above zero. HARES clamps AC to `0.0 W` for `P_dc <= P_s0`, matching NREL
PVWatts (`cmod_pvwattsv7.cpp`), rather than modelling the inverter's
night-time tare draw. External reactive commands and the baseline power
factor are clamped to `0.0 var` too. The sole exception is the autonomous
Volt-VAR response with `q_at_night = true`, which deliberately operates the
inverter as a STATCOM; the default `false` keeps it dark. The PV electrical
summary requires non-negative generation, so a tare draw would be an
unsupported negative generation; the rationale is recorded in
[PHYSICS_DECISIONS.md](../PHYSICS_DECISIONS.md).

## Apparent-Power Rating

**Source**: `crates/hares-equipment/src/pv/config.rs`,
`crates/hares-equipment/src/inverter_limit.rs`

`inverter_capacity_va` is the inverter's apparent-power rating: the base an
IEEE 1547-2018 Volt-VAR request converts to vars, and the VA circle its active
and reactive output is limited to while the profile carries a voltage
response. An omitted value resolves to the effective active-power rating (the
explicit `inverter_capacity_w`, else the array's DC capacity divided by the
`pv_watts` `dc_ac_ratio` when configured, else the array's DC capacity at the
model's 1:1 DC/AC default); a supplied value below it is rejected at the
config boundary, because it cannot describe an inverter. On the active
electrical path (an `inverter_model` or `export_limit_w`) and whenever an
explicit active-power rating is configured, the same effective active-power
rating is the part-load curve's `P_ac0`, the stored `inverter_capacity_w`,
and the IEEE 1547 Volt-Watt and frequency-Watt active-power base, so
active-power droop targets never exceed `P_ac0`. With neither condition, the
legacy scalar path retains its nameplate-times-efficiency droop base for
backward compatibility; its stored active and omitted apparent ratings still
resolve as described above. Volt-VAR uses the apparent-power rating described
above. A VA-oversized inverter (for example 1.11x, the common Category B case)
is modelled by this
rating alone: the DC/AC ratio bounds and the Sandia inverter resolution stay
active-power quantities.

## Autonomous Voltage Response

**Source**: `crates/hares-equipment/src/der1547_voltage.rs`,
`crates/hares-physics/src/constants.rs`

A `der_1547` block may carry `volt_var` and/or `volt_watt`. On IEEE 1547
categories and named IEEE profiles, unset fields take the Category B defaults
with per-field overrides. On `"custom"`, every curve coordinate and
`open_loop_response_time_s` must be specified explicitly (there are no
implicit Category B defaults). `"en_50549_1"`,
`"as_nzs_4777_2_2020_a2_region_a"` and `"iec_61727"` define no autonomous
voltage response and reject `volt_var` and `volt_watt` at initialization.
When configured, both curves drive the inverter autonomously:

- `volt_var` is the IEEE 1547-2018 Table 8 droop (`V1..V4 = 0.92, 0.98, 1.02,
  1.08 pu`, `Q1..Q4 = +0.44, 0, 0, -0.44` of `inverter_capacity_va`, 5 s
  open-loop response). Positive reactive power is absorbing: the inverter
  absorbs vars on an over-voltage and injects them on an under-voltage. The
  request ramps from the reactive power the inverter last delivered by the
  open-loop response time, so a voltage step produces the standard's response
  curve, and `open_loop_response_time_s = 0.0` is the algebraically exact QSTS
  mode. `q_at_night = false` (the generation default) idles the inverter at
  zero active power; `true` keeps the array acting as a STATCOM.
- `volt_watt` is the Table 10 ceiling (`V1 = 1.06`, `V2 = 1.10 pu`,
  `P1 = 1.0`, `P2 = 0.0` of the active-power rating, 10 s open-loop response).
  The ceiling is composed with the frequency-Watt response (the tighter of the
  two governs) and caps the array's injection whatever drives the inverter's
  reactive output; the array's DC operating point is backed out through
  `dc_from_ac`, so no energy the inverter curtailed is counted as produced.

A configured voltage response replaces the legacy minimum-power-factor limit
with the continuous apparent-power circle: the request passes through when
`P^2 + Q^2 <= S^2`, and beyond it the inverter priority alone decides what is
curtailed. A Var-priority inverter therefore delivers the standard's Table 7
example (`PF = 0.414` at `P = 0.20`, `Q = 0.44` of the rating).

## Device Export Cap

`export_limit_w` is a device-terminal AC export ceiling, distinct from the
site-level export limit. The active electrical pipeline (taken when
`inverter_model` or `export_limit_w` is set) runs in this order:

1. Sum the arrays' DC output and convert once through the part-load model, or
   clip the scalar aggregate at `inverter_capacity_w` when only the export cap
   is set. This books `inverter_clipping_kw`.
2. Apply the operator `curtailment_fraction`.
3. Apply `min(power_limit_w, export_limit_w)` and book the reduction as
   `curtailment_kw`.
4. Gate the dead bus (anti-islanding).
5. Run the `der_1547` trip and frequency-droop layer, using the effective
   active-power rating as `p_max_w` even when `export_limit_w == 0.0`, and
   backing the DC operating point out through the active model's exact
   `dc_from_ac` on droop.
6. Compute the autonomous voltage response (Volt-Watt caps the injection and
   backs the DC operating point out; Volt-VAR requests reactive power), then
   apply the inverter priority limit and its VA circle.

When the inverter is online, the curtailment fraction is zero, and neither
grid-support droop nor a VA-circle reactive trade-off backs off the array's DC
operating point, energy is conserved exactly:
`pre_clip_ac_w == final_p_w + inverter_clipping_w + curtailment_w`. When droop
or a Var/CPF VA-circle trade-off lowers delivered active power below the active
rating, DC extraction backs off via `dc_from_ac(final_p_w)` and hardware
`inverter_clipping_w` clears to zero. The legacy path (neither `inverter_model`
nor `export_limit_w`) is unchanged, preserving bitwise parity.

The **site-level** export limit is a separate, whole-premise ceiling
(`SimulationConfig.grid.site_export_limit_w`, or
`GridServiceConfig(site_export_limit_w=...)` in Python; `0.0` is strict
zero-export). The coordinated pipeline caps each source's deliverable export
after the device's own `min(power_limit_w, export_limit_w)`, reserves the
standalone arrays before battery discharge, and allocates the remaining site
budget across the arrays in proportion to their prepared availability with
solar priority over a generator. A DC-coupled hybrid battery's nested `dc_pv`
block shares this same optical and harvest pipeline, so its arrays carry the
same shading, IAM and bifacial models described above.

## Grid-Code Presets

**Source**: `crates/hares-equipment/src/der1547.rs`,
`crates/hares-physics/src/constants.rs`

The PV inverter's `der_1547` block names a grid code: the legacy
`category` (IEEE 1547-2018 abnormal-performance category I, II or III), a
named `grid_code`, or `custom`. The named profiles are `ieee_1547_cat_i`,
`ieee_1547_cat_ii`, `ieee_1547_cat_iii`, `en_50549_1`,
`as_nzs_4777_2_2020_a2_region_a`, `iec_61727` and `custom`; exactly one
of `category` and `grid_code` must be set. The PV inverter is a
non-synchronous generator, so EN 50549-1 resolves its LFSM-O reference to
`FrozenPower` (the pre-disturbance output) and AS/NZS 4777.2 selects the
generation frequency-Watt curve; the battery and EV inverters are
energy-storage inverters and resolve the storage variants of the same
profiles. EN 50549-1 and custom storage apply the Generic equations to the
EV's home charge leg, and AS/NZS storage applies its charge curtailment and
over-frequency ramp, all within SOC and charger limits. IEEE profiles retain
their export-only charge-leg behavior. Away charging remains on its own
site's supply. The named profile's nominal frequency must match the declared
`simulation.grid.frequency_hz`; a named profile pins its nominal and
directs a non-standard service frequency to `custom`.

- `en_50549_1` requires all sixteen DSO-delegated interface-protection
  fields (clause 4.9.3 pins no defaults) and rejects an incomplete set in
  one error naming every absent field.
- `as_nzs_4777_2_2020_a2_region_a` pins the single-stage Region A tables
  and the standard's own generation/storage frequency response. Amd
  3:2026 is not aliased to this profile.
- `iec_61727` is PV-only and has no frequency-Watt function: attaching it
  to an energy-storage inverter or supplying a `fw_*` override fails
  closed.
- `custom` requires all twenty-six core fields, so it can never inherit a
  50 Hz trip point from a 60 Hz default.
- An unconfigured inverter keeps the pre-1547 behaviour and watches the
  service's continuous-operation band: [0.88, 1.10] pu and
  [58.5, 61.2] Hz at 60 Hz, or [0.85, 1.10] pu and [49.0, 51.0] Hz at
  50 Hz.

Deferred (documented in [PHYSICS_DECISIONS.md](../PHYSICS_DECISIONS.md)):
the dynamic-DER pieces not modeled are the 20 s hysteresis hold, enter-service
soft ramp-up, rolling-mean over-voltage, UVRT/OVRT, ROCOF, phase-jump immunity
and anti-islanding.

## Bifacial Rear Irradiance

**Source**: `crates/hares-equipment/src/pv/bifacial.rs`, `crates/hares-equipment/src/pv/shading.rs`

A `bifacial` block adds a rear plane of array. The electrical and thermal
planes couple it differently, matching IEC TS 60904-1-2 and SAM PVWatts:

- `G_elec = G_front_eff + bifaciality_factor × G_rear_eff` drives the DC power
  and the `irradiance_w_m2` telemetry.
- `G_thermal = G_front_eff + G_rear_eff` (unweighted absorption) drives the
  NOCT cell temperature.

Soiling applies to the front only; the rear is reduced by rear shading, then
the rear incidence-angle modifier, then `rear_obstruction_factor`, once.

| `model` | Fields | Effect |
|---------|--------|--------|
| `none` | none | Monofacial. Identical to omitting `bifacial`. |
| `opposite_surface` | `bifaciality_factor` in `(0, 1]`, optional `rear_obstruction_factor` (1.0) | Reads the registered opposite-facing Perez surface at `(tilt = 180 - front_tilt, azimuth = (az + 180) mod 360)`. |
| `ground_view_factor` | `bifaciality_factor`, `ground_clearance_m`, optional `module_length_m` (1.7), optional `ground_albedo`, optional `rear_obstruction_factor` | Single-row 2D Hottel crossed-string configuration-factor model. |

`opposite_surface` registers a second irradiance surface for the array, so
`PvConfig::irradiance_orientations` emits the front orientation followed by the
rear orientation and `array_orientations` stays front-only and 1:1 with
`array_specs`. A dynamic `add_pv`, `add_equipment`, or `replace_equipment`
preflights and initializes both surfaces through the same path, and the roster
reconciliation garbage-collects the rear surface on removal.

### GroundViewFactor scope

`ground_view_factor` is a **single-row isotropic-ground configuration-factor
model**. It computes closed-form crossed-string view factors from the rear
surface to the unshaded ground beyond the row's footprint and to the module's
own shaded footprint, plus the rear sky diffuse and any rear direct beam when
the sun is behind the front plane. It has **no inter-row shading, no row pitch
and no ground-cover-ratio term**: it models one row in isolation. At zero
clearance the rear ground view is the strip beyond the module's upper edge
(`sin(beta) / 2` of the rear hemisphere) plus the diffuse sky reflected from
the module's own shaded footprint; an unbounded clearance tends to
`albedo × GHI × (1 + cos beta) / 2`. It reads horizontal weather and registers
no extra Perez surface.

### SAM LUT and mounting exclusions

An active `iam`, `inverter_model` or `bifacial` model cannot be combined with
`sam_lut_path`: the SAM lookup table already embeds its own optical and
inverter conversion. An active `bifacial` model is also rejected on an
`ArrayType::InsulatedBack` array, which has no rear aperture. Both rules fail
closed at config validation and again at init.

## Inverter Priority Modes

The priority follows the configured response: a profile with a Volt-VAR curve
defaults to **Var** (the autonomous reactive response is the point of
configuring one), and a profile without one keeps the **Watt** default. An
explicit `Der1547Settings.priority` overrides the default, and a runtime
`InverterPriorityMode` signal overrides both for as long as it is in force. A
PV without a `der_1547` block stays Watt priority: real power is never
curtailed to hold vars, matching the battery and EV kVA clamps.

With a configured voltage response the limit is the continuous
apparent-power circle at `inverter_capacity_va`; without one the legacy
minimum-power-factor limit below applies unchanged.

```mermaid
graph TD
    subgraph "Watt Priority"
        WP["Preserve P up to S_cap<br/>Reduce Q: q_max = sqrt(S² - P²)<br/>Legacy limit only: enforce min PF"]
    end
    subgraph "Var Priority"
        VP["Preserve |Q|<br/>Reduce P: p_out = sqrt(S² - Q²)<br/>Legacy limit only: enforce min PF ceiling"]
    end
    subgraph "Constant PF"
        CPF["Scale P and Q equally<br/>scale = S_cap / S_in<br/>Preserves power factor"]
    end
```

The minimum power factor (default 0.8) belongs to the legacy limit: in Watt
and Var modes it bounds `|Q| <= |P| * tan(acos(min_pf))`, but only for a
profile with no configured voltage response. A configured response uses the
continuous circle, so the priority alone decides what is curtailed.

**Behavior at zero real power (P = 0)**, under the legacy limit: with the
reactive request overloading the inverter (within the rating every mode passes
the request unchanged), the modes disagree:

| Mode | Q at P = 0 |
|------|------------|
| Watt | Q falls to zero with P (the min-pf bound `|Q| <= |P|·tan(acos(min_pf))` is zero) |
| Var | Q falls to zero with P (the Q ceiling is proportional to P) |
| Constant PF | the request is scaled to the rating preserving the power factor: the full reactive output up to the apparent-power cap (full Q at zero P) |

## Control Signals

| Signal | Effect |
|--------|--------|
| `PowerLimit` | Caps AC output: `p_out = min(p, limit)` |
| `PowerSetpoint` | Treats `active_power_w` as upper limit; optional Q setpoint |
| `CurtailmentPercent` | Fractional curtailment: `p *= (1 - fraction)` |
| `ReactiveSetpoint` | Sets Q directly (bypasses PF calculation) |
| `PowerFactorSetpoint` | Computes Q from P: `Q = P * tan(acos(pf))` |
| `ReactiveModeRelease` | Returns reactive control to the autonomous response |
| `InverterPriorityMode` | Switches between Watt/Var/Cpf |

Order of application: sum arrays -> AC conversion -> curtailment % ->
absolute/device export limit -> dead-bus and IEEE 1547 trip -> frequency-Watt
and Volt-Watt composition -> reactive authority (external Q, power factor or
Volt-VAR) -> inverter limits and the VA circle (including any remaining
hardware clipping)

## Reactive Power

PV supports full reactive control with unified sign convention per [power-factor.md](./power-factor.md): one signed bus Q used identically on port, CoreOutput, and telemetry (positive = absorbing vars, negative = supplying vars). A debug-build validator asserts all three channels agree on every step.

**Control precedence** (highest first):

1. An external reactive command: `ReactiveSetpoint` or `PowerSetpoint.reactive_power_var`, passed through as-commanded (positive = absorbing). A commanded zero is an override like any other.
2. An explicit `PowerFactorSetpoint`, held on the live active power: `Q = -|P_gen| · tan(acos(pf))`.
3. The autonomous response: the Volt-VAR curve when the profile configures one, else the baseline `PvConfig.power_factor` (default 1.0), which gives `Q = -|P_gen| · tan(acos(pf))` (a generating PV at pf < 1 supplies vars to the bus, making bus Q negative).

`ReactiveModeRelease` returns the inverter to the autonomous response,
restoring the config's displacement power factor and handing reactive control
back to the Volt-VAR curve. The transfer is bumpless: the request ramps from
the reactive power the inverter last delivered through the profile's
open-loop response time, whichever authority produced it.

**Sign convention**: The default pf=1.0 path produces Q=0 (unchanged from pre-PF behaviour). At pf < 1, the baseline produces negative bus Q because a generating inverter supplies vars. The `ReactiveSetpoint` passes through as-commanded with no sign flip.

**Inverter limits**: With a configured voltage response, the apparent-power
rating `inverter_capacity_va` caps |S| through the inverter priority modes
(Watt/Var/Constant PF) using the continuous circle. Without one, the effective
active-power rating caps the legacy limit, which also enforces the legacy
minimum power factor (default 0.8).

### Control Signals (Reactive)

| Signal | Effect |
|--------|--------|
| `ReactiveSetpoint { var }` | Sets Q directly, bypasses PF calculation. Positive = absorbing |
| `PowerFactorSetpoint { power_factor }` | Updates `self.power_factor`, clears `q_setpoint_var` (`None`). Produces `Q = -\|P_gen\| · tan(acos(pf))` |
| `PowerSetpoint.reactive_power_var` | Sets `q_setpoint_var` as absolute override |
| `ReactiveModeRelease` | Returns reactive control to the autonomous response, restoring the config's displacement power factor |
| `InverterPriorityMode` | Switches Watt/Var/Constant PF priority |

## Port Interactions

- **Electrical**: `active_power_w = -final_p_w` (generation = negative), `reactive_power_var = final_q_var` (signed, un-negated - matches CoreOutput and telemetry)
- No thermal or fuel ports

## Telemetry

| Field | Description |
|-------|-------------|
| `dc_power_kw` | Total DC before inverter/curtailment |
| `ac_power_kw` | Final AC output after all limits |
| `reactive_power_kvar` | Signed bus reactive power (positive = absorbing, negative = supplying). Same value on port, CoreOutput, and telemetry |
| `cell_temp_c` | Capacity-weighted mean cell temperature |
| `irradiance_w_m2` | Capacity-weighted mean POA irradiance |
| `curtailment_kw` | Power removed by the absolute `power_limit_w` or device `export_limit_w` |
| `inverter_clipping_kw` | Power lost to inverter AC capacity |
| `soiling_ratio` | Kimber model output (1.0 = clean) |
| `shading_factor` | Capacity-weighted mean of the per-array POA-weighted effective shading fraction (1.0 = unshaded) |
| `inverter_efficiency` | The realised AC/DC ratio (`final_p_w / total_dc_power_w`) when a part-load model is active; otherwise the scalar `inverter_efficiency` |
| `iam_factor` | Internal, declared only when an array has an active IAM model: capacity-weighted post-IAM front POA over pre-IAM shaded front POA (1.0 when the denominator is zero) |
| `rear_irradiance_w_m2` | Internal, declared only when an array has an active bifacial model: capacity-weighted effective rear POA after rear shading, IAM and `rear_obstruction_factor`, before the bifaciality factor |
| `der1547_vv_q_pu` | Internal: the autonomous Volt-VAR request this step, per unit of `inverter_capacity_va`, IEEE injection-positive (0.0 while an external reactive command or power factor replaces the request, and with no curve) |
| `der1547_vw_limit_pu` | Internal: the Volt-Watt active-power ceiling this step, per unit of the active-power rating, IEEE injection-positive (0.0 with no curve) |
| `q_source` | Internal: which reactive authority produced the step's Q (0 = none, including a unity displacement power factor; 1 = reactive setpoint, 2 = power factor, 3 = power setpoint, 4 = volt_var) |

## Python Sizing

**Source**: `crates/hares-physics/src/pv_sizing.rs`, `crates/hares-python/src/py_pv_sizing.rs`

`hares.size_pv_system` and `Dwelling.estimate_pv_capacity` size a system to
a `target_w` within `[min_w, max_w]`. `min_w` defaults to `0.0`, so
sub-2,000 W microinverter and balcony systems are sized directly (for
example 400/600/800 W targets at 200 W panels give exactly 2/3/4 panels). A
roof that fits zero panels fails (the internal Rust variant is
`InsufficientRoof`) rather than returning a zero-panel result. Whole-panel
rounding never exceeds `max_w`, so a `[min_w, max_w]` window containing no
whole-panel multiple fails. Inverter or main-panel limits that make `min_w`
unattainable fail rather than returning a smaller or zero-panel system, and
reversed, negative, or non-finite target bounds fail (`InvalidSizingBounds`)
before any clamping. Non-finite or non-positive `inverter_ac_w` and
`max_dc_ac_ratio` values are likewise rejected before sizing.

The interconnection check follows the service's busbar rule. Without a
service it is the NEC 2023 Art. 705.12(B)(2) rule: the continuous backfeed
current is `(1.20 * busbar - main_breaker) / 1.25`, so a 100 A busbar with
a 100 A main breaker permits 16 A (3840 W AC) and a 200 A busbar with a
200 A main breaker permits 32 A (7680 W AC). Passing a `service` preset
name or explicit table (on `size_pv_system` and
`Dwelling.estimate_pv_capacity`, where the dwelling defaults to its
resolved grid service) selects `Nec120PercentOppositeEnds`, `ServiceRated`
(`I_inv <= min(busbar, main)`) or `IecLoadSideSummation` (`I_inv <=
busbar - main`, failing closed when either rating is absent), converting
current to power with the service's unity-PF voltage (240 V split phase,
230 V single phase, `sqrt(3) * 400 V` three-phase wye).
`hares.required_service_ampacity` is the fallible inverse, returning the
smallest standard rating or raising `ValueError` when the target exceeds
the series. Declaring an explicit service ampacity together with
`main_panel_ampacity` or `main_breaker_ampacity` fails closed.

In Python all of these failures raise `ValueError`; the Rust variant names
above (`InsufficientRoof`, `InvalidSizingBounds`) are internal detail and are
not surfaced to callers.

## Grid Outage Behaviour

IEEE 1547 anti-islanding: on a de-energized bus the grid-following inverter
trips: no AC export, no DC extraction, no vars. When the home is islanded
on a grid-forming source (battery/generator), the bus stays energized and PV
keeps producing. PV itself is never an island source. See
[outage-behavior.md](../outage-behavior.md).
