# HVAC Equipment Models

[Back to Architecture](../architecture.md)

HVAC equipment in HARES covers heating, cooling, and dehumidification for conditioned zones. All HVAC models share a common thermostat FSM and duct distribution system, with equipment-specific physics for capacity and efficiency.

## Operating-Mode Codes

There is exactly one numeric encoding of operating modes: `OperatingMode::as_code()` (`crates/hares-types/src/equipment.rs`), the `#[repr(u8)]` enum discriminant as `f64`. The `operating_mode` telemetry key, the CSV/Parquet "Mode" columns, and the Parquet `MODE_ORDINALS` metadata (`crates/hares-output/src/columns.rs`) all use it.

| Code | Mode | | Code | Mode |
|------|------|-|------|------|
| 0 | Off | | 7 | HeatingHP |
| 1 | Heating | | 8 | HeatingER |
| 2 | Cooling | | 9 | HeatingHPAndER |
| 3 | Defrost | | 10 | HeatPumpWH |
| 4 | Standby | | 11 | BackupElement |
| 5 | Charging | | 12 | On |
| 6 | Discharging | | | |

## Sub-Metering Telemetry

The served extensive telemetry channels carry the unit's actual delivered values at up to 100 percent of its nameplate: the declared HPXML load fraction is not a runtime multiplier (see [Sequential HVAC Load Allocation](#sequential-hvac-load-allocation)), it is consumed by the sequential plan and, on the legacy scalar path, by autosizing. The per-component power sub-meters (`compressor_kw`, `fan_kw`, `crankcase_kw`, `backup_er_kw`, `pan_heater_kw`, `pump_power_kw`), the thermal and moisture channels, and the capacity and duct-loss channels sum to the unit total; verbosity 8 reports `Crankcase Power (kW)` on heat-pump heaters beside the other heater diagnostic columns. The served cooling channels (`coil_sensible_cooling_w`, `coil_latent_cooling_w`, `sensible_cooling_w`, `latent_cooling_w`, `latent_gains_w`, `fan_heat_w`, `duct_loss_w`, `economizer_free_cooling_w`, `economizer_oa_flow_m3_s`) and the served heating channels (`thermal_output_w`, `hp_capacity_w`, `er_capacity_w`, `heating_latent_w`, `defrost_q_w`, `defrost_extra_power_w`, `duct_loss_w`) feed the step's thermal-port and humidity-port contributions, EBM thermal input, and `CoreOutput` flows, with duct-distribution, DSE, and fan/economizer netting applied where those boundaries require it. `duct_infiltration_w` is an additive internal channel for the served-zone sensible load from duct-driven envelope infiltration; it is never emitted as an output column. The GSHP cooling borehole balance pairs served coil sensible and latent cooling with the compressor draw (`last_compressor_w`, post-voltage). The GSHP heating balance records `-(hp_capacity_w - step.compressor_w)`, likewise from served compressor-coil heat and compressor draw, excluding resistive-defrost zone heat. The telemetry keys keep their reporting spellings; power values use watts (SI), while flows and other physical channels keep their declared SI units. `defrost_extra_power_w` is served like the other channels and is a diagnostic in W of the defrost draw at the unit (for reverse-cycle defrost it is already contained in `compressor_kw`; for resistive defrost it is a separate resistive element reported only by this key). `hp_capacity_w` is compressor-coil delivery; continuous and discrete resistive-defrost zone heat instead joins backup resistance delivery in `er_capacity_w`.

## Sequential HVAC Load Allocation

**Source**: `crates/hares-core/src/dwelling/sequential_hvac.rs`, `crates/hares-core/src/dwelling/step_pipeline.rs`, `crates/hares-core/src/dwelling/autosize.rs`

A `(zone, axis)` served by more than one space-conditioning system, or by a single system that declares only part of its axis load, is planned once at roster freeze. The plan groups the systems by `(zone, axis)`, validates the per-axis aggregate declared fraction `F = sum(f_i)` fail-closed above `1.01` (sums in `(1.0, 1.01]` are accepted unclamped rounding), and orders the members by their HPXML source rank. A single full-fraction system bypasses the plan and executes the legacy path bit for bit.

The source rank matches OpenStudio-HPXML `get_hpxml_hvac_systems` (`hvac.rb:5482`):

1. Standalone `CoolingSystem` entries in HPXML document order, with a central furnace sharing the lead cooling system's `HVACDistribution` attached to it.
2. The remaining non-backup standalone `HeatingSystem` entries in document order.
3. `HeatPump` entries in document order, stably sorted by `BackupSystem/@idref` (absent first, then lexicographically).
4. A separate heat-pump backup heating system last. HARES holds it at a zero share so it cannot run alongside the primary; separate-backup graph resolution is out of scope.

Each member's share of the remaining sensible load is `s_i = round5((f_i / R).min(1.0))`, with `R` the remaining declared fraction, and the virtual residual share is `s_0 = round5(1 - F)` for `0 < F < 1.0`. In Step 3 each member is armed with its share, stepped without a second `update_control`, and its actual signed delivery is read back from the zone's thermal slot, so a capacity-limited or locked-out member cascades its shortfall to the next.

The virtual residual `s_0 * Q` is injected onto the dedicated `ThermalCategory::ResidualIdealHvac` only when the real systems actually deliver this step and at least one member sits on an energized, non-islanded bus. A blackout, an island, an unavailable period, or a forced-off override therefore suppresses the residual together with the real delivery, and the real systems still use `F * Q` so they cannot silently absorb the unmodeled `1 - F` share. A cooling residual is delivered at a `10 C` ideal supply air temperature and condenses the zone humidity above the `10 C` saturated humidity ratio, writing the matching moisture mass flow to the zone humidity port when a matching declared humidity accumulator is present so the thermal and humidity balances stay consistent. Heating and dry air deliver no latent; zones at or below `10 C + 1e-5 K` receive neither sensible nor latent residual cooling, and invalid or non-finite cooling-zone state fails closed. The category is excluded from the HVAC delivered telemetry, the COP metrics, the duct-distribution activity, and the operable-window interlock. Its dedicated `Residual Ideal HVAC Delivered (W)` column is observe-only, and the residual also contributes to `Net Sensible Heat Gain - Indoor (W)` as part of the zone heat input.

Legacy single-zone autosizing scales the raw zone design heating, cooling, and backup loads by the axis fraction (`fraction_heating_load_served` for heating and backup, `fraction_cooling_load_served` for cooling, each falling back to `fraction_load_served`, default `1.0`) before the ACCA Manual S oversizing factors and the `<AutosizingLimits>` clamps. A partial single-zone system is sized once to `f * Q_design` and delivers up to its whole autosized nameplate with no `f^2` starvation. Simultaneous multi-zone autosizing does not scale the raw zone load: the fraction remains a delivery share. On either path, a resolved fraction of `0.0` skips the design-day solve and keeps the positive-capacity floor while runtime stays in `Standby`.

## Efficiency Ratings and Multi-Speed Resolution

**Source**: `crates/hares-input/src/hvac_rating.rs`, `crates/hares-input/src/defaults/hvac_curves.rs`, `crates/hares-input/src/defaults/multispeed.rs`, `crates/hares-input/src/hpxml/resolve_hvac.rs`, `crates/hares-physics/src/hvac_ratings.rs`

HPXML efficiency ratings flow through a typed vocabulary of twelve live metrics (`SEER`, `SEER2`, `EER`, `EER2`, `CEER`, `kW/ton`, `HSPF`, `HSPF2`, `AFUE`, `Percent`, `COP`, `CSPF`). Each cross-metric conversion happens exactly once, at the site the table below names:

| Stated metric | Canonical metric | Conversion |
|---------------|------------------|------------|
| `SEER2` | `SEER` | divided by 0.95 (ducted) or 1.00 (ductless), MINHERS Addendum 71f |
| `EER2` | `EER` | divided by 0.95 (ducted) or 1.00 (ductless), ANSI/RESNET/ICC 301-2022 Addendum C-2024 Table 4.4.4.1(1) |
| `CEER` | `EER` | multiplied by 1.01 (CEC conversion table, as OpenStudio-HPXML); room air conditioners only, rejected fail-closed on central and mini-split equipment, and there only when no other stated cooling metric fills the `EER` slot |
| `kW/ton` | `EER` | inverted exactly (`12 / kW/ton`) |
| `HSPF2` | `HSPF` | divided by 0.85 (ducted) or 0.90 (ductless), MINHERS Addendum 71f |
| `AFUE` | fraction (HPXML), percent (defaults store) | HPXML furnaces currently resolve analytically at one speed using fractional AFUE directly; the defaults store indexes the shipped 2-speed `Gas Furnace` rows in percent (`80`, `90`) for direct library callers |
| `Percent` | fraction | a value above 1.0 divided by 100 |
| `COP` | `EER` (cooling), `COP` (heating) | a cooling COP multiplied by 3.412141633 into the EER slot by the resolver's rating precedence; a heating COP passes through |
| `CSPF` | `CSPF` (native multi-speed), `EER` (fixed speed), or `SEER` (scoped fallback) | native lookup first; ISO 16358-1 for fixed speed; Park et al. (2020) Table B1 for the scoped fallback |

Inside the defaults store the lookups are strictly kind-isolated: a query in one rating kind never reads another kind's rows. Cross-metric conversions happen only at the sites the table above names, never inside the store. Native multi-speed `CSPF` keeps its own kind and its raw stated value for the first defaults lookup; only a native-family miss can enter the scoped Park bridge.

### Continuous Multi-Speed Resolution

Multi-speed stage tables (per-stage capacity ratios, COPs, and SHRs) resolve from `defaults/HVAC Multispeed Parameters.csv` through `DefaultsStore::resolve_hvac_multispeed`, which resolves continuously instead of requiring an exact keyed row:

- **Exact hit (fast path):** a requested rating matching a stored anchor within `1e-12` returns the stored row by reference, with no interpolation arithmetic and no per-stage allocation. The borrow survives only at a declared stage count: an exact rating that still downsamples copies and subsamples the row.
- **In-range interpolation:** a rating strictly between two anchors linearly interpolates the bracketing rows' stage COPs and SHRs. Bracket shape is validated fail-closed: the two brackets' capacity ratios must agree within `1e-12` and their SHR counts must match, otherwise resolution fails with an incompatible-bracket error rather than averaging unlike tables. Capacity and airflow ratios come from the lower bracket; a disagreement between the brackets' airflow ratios is recorded as an advisory flag only (the CSV's `Air Flow Ratio` columns are parsed and required at CSV load time even though they remain unread by the fan model, so the flag never changes fan behavior).
- **Out-of-range extrapolation:** a rating beyond the family's anchors scales the boundary anchor proportionally (`cops[i] * (rating / anchor)`, or `cops[i] * (anchor / rating)` for inverse `kW/ton` ratings), holds the ratios and SHRs at the boundary anchor, and clamps the result to the metric's physical bounds: combustion efficiencies (`AFUE`, `Percent`) to [0.5, 1.0], every other metric to [0.5, 20.0]. A clamped extrapolation is flagged.
- **Curves are never interpolated across efficiency tiers:** the biquadratic temperature curves, PLR quadratics, and flow-fraction curves always come from one selected curve family (see the fallback table below); only the stage scalars interpolate. For a declared 4-speed `SEER` `MSHP Cooler` match, the resolver subsequently applies the legacy SEER SHR and capacity-ratio scaling after interpolation.
- **Cross-speed selection is downsample-only:** when the store carries the requested rating kind only at more speeds than requested, the endpoints-preserving subset `round(k * (m - 1) / (n - 1))` for `k = 0..n-1` is selected, `m` being the stored family's stage count and `n` the requested count. A 4-speed family answering a 2-speed request yields stages `[0, 3]` and keeps the source top-capacity ratio (`1.2` on the shipped MSHP rows) rather than renormalizing to 1.0, so the top stage stays coupled to its overdrive point. The store never upsamples: a request for more speeds than any family of that kind carries returns a no-family error.
- **A miss is refused, not substituted:** no family for the requested kind, or incompatible interpolation brackets, returns the store's structured error; the resolver never answers from another rating kind. It reports one warning naming the miss and any curve fallback. When the store carries multispeed data, a non-mini-split axis then collapses to one speed so a builder never sees a multi-speed count without stage data; a mini-split instead keeps its declared stage count on its internal fallback ladder. An empty store deliberately leaves the inferred count for the equipment's own fallback. A `CSPF` axis fails the whole resolve closed (see below).
- **Observability:** exact hits and routine in-range interpolation log at debug level only. Any of extrapolation, clamping, downsampling, curve fallback, or the CSPF bridge emits exactly one consolidated warning per axis naming what degraded.

### Mini-Split Speed Modes and Curve Fallbacks

A mini-split whose HPXML document omits `<CompressorType>` keeps the four-speed variable-speed model (the reference default). A declared compressor type is honored end to end as genuine speed control:

| `<CompressorType>` | Cooling control | Heating control |
|--------------------|-----------------|-----------------|
| `single stage` | `SingleSpeed` | `SingleSpeed` |
| `two stage` | `TwoSpeedSetpoint` | `TwoSpeedTime` |
| `variable speed` | `VariableSpeedIdeal` (4 stages) | `VariableSpeedIdeal` (4 stages) |

The mini-split curve families follow the declared stage count, borrowing a shipped family when the equipment's own family has no variant for it:

| Equipment | Speeds | Curve family | Fallback |
|-----------|--------|--------------|----------|
| MSHP Cooler | 4 | `MSHP Cooler.csv` `Variable_1..4` | none |
| MSHP Cooler | 2 | `ASHP Cooler.csv` `Double_1..2` | yes |
| MSHP Cooler | 1 | `ASHP Cooler.csv` `Single_1` | yes |
| MSHP Heater | 4 | `MSHP Heater.csv` `Variable_1..4` | none |
| MSHP Heater | 2 | `ASHP Heater.csv` `Double_1..2` | yes |
| MSHP Heater | 1 | `MSHP Heater.csv` `Single_1` | none |

Every fallback is named in the axis's consolidated warning.

### Analytical Single-Speed Policy

A unit declared at one speed never queries the multispeed CSV on either axis. Its rated point converts analytically: `EIR = 3.412141633 / rating` for a stated `SEER` or `EER`, `EIR = 1 / COP` for a stated COP, the fractional `AFUE` as-is, or the ISO 16358-1 conversion for a fixed-speed `CSPF`. A stated `HSPF` on a single-speed air-source heat pump (`ASHP`/`MSHP` heater or cooler) converts through the OpenStudio-HPXML 47 F gross rated COP regression, `COP_47 = 0.0353*HSPF^2 + 0.0331*HSPF + 0.9447` and `EIR_47 = 1 / COP_47` (`crates/hares-physics/src/hvac_ratings.rs`), because seasonal HSPF already folds in cold-weather degradation, defrost, fan power, and cycling losses that treating it as the 47 F gross point would double-count; ground- and water-source heat pumps keep `EIR = 3.412141633 / HSPF`. A non-finite or non-positive `HSPF` or `HSPF2` fails closed at the HPXML boundary. For central air conditioners and heat pumps, the stage EIR is the gross compressor/coil EIR and the indoor fan is modeled separately, so a CSV stage row derived from net (fan-inclusive) test ratings would double-count indoor fan energy. Room AC instead keeps its whole-unit EER/CEER rating boundary and has no separate default blower, as described below. A one-speed request therefore never borrows a multi-speed family either; the single-speed model is analytical all the way down.

### ISO 16358-1 CSPF Cooling

`AnnualCoolingEfficiency` with `Units="CSPF"` is accepted on cooling channels only (heating and backup channels reject it). Speed inference follows the equipment class: a room air conditioner is always scalar, never enters the SEER/EER threshold inference, and rejects an explicit multi-speed declaration; a mini-split defaults to four speeds and honors an explicit `<CompressorType>`; a ducted central air conditioner or air-to-air heat pump rated only in `CSPF` must declare `<CompressorType>` and fails closed without one.

A fixed-speed air-cooled unit converts analytically per ISO 16358-1:2013 Clause 6.4 (`crates/hares-physics/src/hvac_ratings.rs`): the seasonal load and energy are summed over the standard's 15-bin T1 temperature distribution (1,817 h, load line 20 C to 35 C, capacity/power ratios 1.077/0.914, cycling coefficient `C_D = 0.25`), which makes the ratio `alpha` between `CSPF` and the rated 35 C COP a constant of the bin distribution (`alpha = 1.0619019842759088`):

```
COP_35 = CSPF / alpha        EIR_35 = alpha / CSPF
```

The conversion is scoped strictly to the standard's air-cooled coverage (ISO 5151, ISO 13253, ISO 15042): room air conditioners, single-speed central air conditioners, and single-speed ASHP and MSHP coolers. Fixed-speed ground-source and water-source heat pumps fail closed: the air-side T1 bins and the air-cooled cycling coefficient do not describe a ground or water loop, so no conversion applies. Fixed-speed air-cooled units also receive `plf_cd = 0.25` (the Clause 6.4.4 cycling degradation coefficient) through the typed configs' explicit `plf_cd` override, without touching the Winkler startup ramp.

A multi-speed `CSPF` unit resolves in precedence order:

1. Native `CSPF` rows in the loaded defaults (including equipment-specific custom CSVs) resolve directly without the Park bridge or its warning. The usual degraded-resolution reporting still applies: native extrapolation, downsampling, or a mini-split curve fallback warns exactly as it does for any other rating kind.
2. Otherwise, and only for a 4-speed ductless MSHP Cooler whose declared 4-speed SEER family resolves as declared, the Park et al. (2020) Table B1 alternative linear fit bridges the rating: `SEER = 1.039 * CSPF - 0.088` in Wh/Wh. The bridged SEER must lie inside the paper's Table 4 market-screening envelope ([4.10, 12.31] Wh/Wh), and the bridge emits one consolidated warning naming the citation, the market-screening caveat (the fit is a market-screening approximation, not a primary-source rating conversion), and the native-CSV override. Citation note: the `R^2 = 1.000` statistic belongs to this Table B1 linear equation; the paper's primary sigmoid fit and its statistics are a different equation and are never attached here.
3. Every other multi-speed `CSPF` configuration without native rows (two-speed mini-splits, ducted equipment, ground- and water-source heat pumps) fails closed with a missing-rated-point error naming the equipment and why no conversion applies.

## Typed Performance Curves and Python DX API

**Source**: `crates/hares-equipment/src/hvac/curve_config.rs`, `crates/hares-input/src/hpxml/resolve_hvac.rs`, `crates/hares-python/src/py_hvac.rs`, `python/hares/_hares_types.py`

### Typed Curve Schema

The typed curve set (`HvacCurveSetConfig`, `#[serde(deny_unknown_fields)]`) replaces the legacy coefficient strings for programmatic and Python DX equipment:

| Field | Shape | Meaning |
|-------|-------|---------|
| `stages` | `[HvacStageCurvesConfig]`, required, non-empty | One entry broadcasts across every effective stage; otherwise the length must equal the effective stage count |
| `bounds` | `HvacCurveBoundsConfig` | Declared temperature and dimensionless bounds |
| `rated_point` | `HvacCurveRatingPointConfig` | Rated anchor `{x1_c, x2_c}` used by the positivity and normalization checks |

A stage carries `capacity_ft` and `eir_ft` (six-coefficient biquadratics), `capacity_ff`, `eir_ff`, and `plf_fplr` (three-coefficient quadratics), and per-stage `bounds`. `capacity_ft`/`eir_ft` are paired per stage and across stages, as are `capacity_ff`/`eir_ff`; for a multi-stage set `plf_fplr` is supplied on every stage or none. Temperature bounds pair each axis (`x1_min_c` with `x1_max_c`, `x2_min_c` with `x2_max_c`); flow and part-load bounds pair likewise. An unknown key, a wrong type, a bad array length, a vacuous all-`None` stage, or an empty bounds object is a hard error. A config that declares both `curves` and any legacy coefficient string (including a blank string), or both a `plf_fplr` curve and an explicit `plf_cd`, fails closed at init.

### Analytical Validation Envelopes

Curve-set validation during equipment initialization proves positivity analytically rather than by grid sampling. The biquadratic temperature curves are checked over at most nine candidate points (four corners, the four edge vertices, and the interior stationary point when the Hessian is well conditioned), and the quadratic flow and part-load curves over at most three (endpoints and the vertex). The validation domain for a temperature axis is the declared `curves.bounds` interval when present, otherwise a mode-scoped HARES operating envelope:

| Mode | `x1` (indoor) | `x2` (outdoor/source) |
|------|---------------|-----------------------|
| Cooling, air | 13.88 to 23.88 C | 18.33 to 51.66 C |
| Heating, air | 15.0 to 27.0 C | -20.0 to 20.0 C |
| Cooling, water | 13.88 to 23.88 C | 5.0 to 35.0 C |
| Heating, water | 15.0 to 27.0 C | 0.0 to 30.0 C |

Flow-fraction curves default to `[0.5, 1.5]` when no bound is declared. Full-domain `capacity_ft > 0.0` is deliberately not required, so cold-climate negative capacity diagnostics survive. Rated-point positivity (`capacity_ft`, `eir_ft`, `capacity_ff`, `eir_ff` at the rated anchor and at flow fraction 1.0) is always enforced. A runtime `1e-6` floor on EIR outputs guards against out-of-envelope extrapolation, with a one-shot warning per equipment instance when it engages.

### Bounds Precedence

Effective bounds resolve per axis in strict order:

```text
stage.bounds > curves.bounds > parent flat field > runtime default
```

When a parent flat bound and `curves.bounds` disagree on the same axis, `curves.bounds` wins and one bounded structured warning names both paths and values. A non-fatal normalization warning also fires when a curve's rated-point or `PLF(1.0)` value departs from 1.0 beyond the documented tolerance.

### Python DX and Mini-Split Constructors

`RoomAC`, `MSHPCooler`, and `MSHPHeater` are first-class constructors, and `GSHPHeater` and `GSHPCooler` construct ground-source heat pumps with their borehole geometry and circulation-pump keywords. The six air-side DX constructors (`AirConditioner`, `RoomAC`, `ASHPHeater`, `ASHPCooler`, `MSHPHeater`, `MSHPCooler`) accept `curves`, `rating`, and their applicable stage ladder and speed-control keywords. `ASHPHeater` and `MSHPHeater` also accept keyword-only `cop`, `hp_lockout_temp_c`, and `er_lockout_temp_c`; `cop` uses the `COP` rating kind and conflicts with `hspf`, `rating`, or `stage_eirs`. `stage_shrs` is accepted by the central and heat-pump cooling constructors (`AirConditioner`, `ASHPCooler`, `MSHPCooler`), and `plf_cd` by the four air-side cooling constructors (`AirConditioner`, `RoomAC`, `ASHPCooler`, `MSHPCooler`); `ASHPHeater` and `MSHPHeater` accept `min_compressor_fraction`. On fixed-capacity multi-stage equipment, `stage_capacities_w` can replace a redundant scalar `capacity_w`: the final stage supplies the rated scalar during composition. Likewise, the final `stage_eirs` entry supplies an omitted scalar EIR. The `curves` keyword is a plain dict deserialized into `HvacCurveSetConfig`; `rating` is a `{kind, value}` dict using the canonical uppercase metric names. `RoomAC` is scalar: it has no `fan_power_w` parameter or multi-stage parameters and rejects a multi-stage `curves` set. A declared `rating` conflicts with an explicit `eir`/`eer`/`seer`/`hspf` on the same constructor. The ten applicable HVAC constructors (`AirConditioner`, `RoomAC`, `ASHPHeater`, `ASHPCooler`, `MSHPHeater`, `MSHPCooler`, `GSHPHeater`, `GSHPCooler`, `ElectricFurnace`, `ElectricBoiler`) also accept a keyword-only `secondary_pf` table that retargets a secondary motor's reactive power factor. The six air-side DX constructors and `ElectricFurnace` accept `{"fan": pf}`; `GSHPHeater` and `GSHPCooler` accept `{"fan": pf, "pump": pf}`; `ElectricBoiler` accepts `{"pump": pf}`. A component the unit does not have is refused at construction.

A single-head mini-split routes to the `MSHP Cooler` / `MSHP Heater` class, so it takes the mini-split defaults (a four-speed variable-speed ladder, the mini-split curve family, and no required ASHP backup capacity). HPXML resolution assigns the 15 W / 0 C crankcase default to the mini-split heating side or a cooling-only HPXML cooler; direct Python cooler construction defaults to 0 W so a paired heating-side heater owns the load. `ASHPCooler(..., is_mini_split=True)` and `ASHPHeater(..., is_mini_split=True)` take the same route. A `<HeatPump>` carrying the `<extension><MultiHeadMiniSplit>` declaration instead builds one canonical `"Multi Head Mini Split"` composite (see [Multi-Head Mini Split](#multi-head-mini-split) below).

### Stage-Table Inspection

Two read-only surfaces expose the composition-resolved stage table of a DX unit:

- `DwellingBlueprint.hvac_stage_table(name)` and `DwellingBlueprintRef.hvac_stage_table(name)` read the composition-resolved spec before the build. While the capacity is deferred to autosizing, `stage_capacities_w` is `None` and `stage_capacity_ratios` is already populated.
- `Dwelling.hvac_stage_table(name)` reads the post-autosize spec with dwelling-level overrides applied, so `stage_capacities_w` and overridden `curves` reflect the running unit even for an autosized or overridden system.

Both return `None` for an absent or non-DX equipment name, including a name whose DX unit was replaced by a non-DX unit. The blueprint builder's table follows pre-build equipment edits; a live `Dwelling.add_equipment` or `replace_equipment` installs or refreshes the post-autosize table for a DX unit. The returned `HvacStageTable` dict carries the capacity ladder, the ratios, the stage EIRs, the optional stage SHRs, the typed `curves`, the speed-control mode (as its Python literal token), the PLF coefficient, and the declared `rating`.

A multi-head composite bypasses the single-head DX stage-table path and exposes its own read-only summary through `DwellingBlueprint.multi_head_stage_table(name)` and `Dwelling.multi_head_stage_table(name)`; see [Multi-Head Mini Split](#multi-head-mini-split).

## Blower Affinity Law and Design Airflow

**Source**: `crates/hares-equipment/src/hvac/staging.rs`, `crates/hares-equipment/src/hvac/core_config.rs`, `crates/hares-core/src/dwelling/design_airflow.rs`

Forced-air HVAC fans follow the cubic affinity law:

```text
fan_power_w(q) = (q / q_design)^2 * fan_power_w_per_m3_s * q
```

where `q` is the delivered airflow [m3/s] and `q_design` is the shared
blower design airflow [m3/s]. The arithmetic uses explicit multiplication
(no `powi`), returns zero for non-positive flow or specific fan power,
and short-circuits to the exact linear product
`fan_power_w_per_m3_s * q` when `q == q_design` or `q_design <= 0.0`, so
the design point is bitwise identical (0 ULP) to the rated draw. Discrete
multi-stage blending evaluates each bracketing stage's full-on fan power
through the same law and blends linearly in ideal discrete multi-stage
mode (`is_ideal_discrete`), which applies cubic scaling without Jensen
bias. Each stage coil evaluates its entering air with that stage's own
full-on fan shaft heat, and the resulting stage SHRs blend by corrected
capacity; the metered fan draw is the linear stage blend.

An absolute `fan_power_w` declaration is normalized at the unit's own
maximum primary-stage airflow `Q_own_max = C_own_max * airflow_m3_s_per_w`,
where `C_own_max` is the charge-defect-adjusted primary capacity
`max_capacity_w * (1 + CC_CHARGE_DEFECT * charge_defect_ratio)` (with
`CC_CHARGE_DEFECT = 0.9` for DX equipment and unadjusted `max_capacity_w` for
furnaces; `max_capacity_w` is `max(rated capacity, primary-stage capacities)`
for furnaces and the top primary stage or rated capacity for DX equipment):
`fan_power_w_per_m3_s = P_abs / Q_own_max`. On a
shared air handler whose resolved design airflow `Q_design` exceeds
`Q_own_max`, the fan curve evaluates at the unit's own max stage as
`P(Q_own_max) = P_abs * (Q_own_max / Q_design)^2`. Examples: a staged gas
furnace rated at 8 kW with a 10 kW maximum stage and `P_abs = 400 W`
normalizes to `400 / Q_own_max` and draws 400 W at 10 kW and
`400 * 0.8^3 = 204.8 W` at 8 kW; on a shared air handler with
`Q_design = 2 * Q_own_max` the same declaration draws
`400 * (1/2)^2 = 100 W` at `Q_own_max`.

`RoomAcConfig.fan_power_w_per_m3_s` is optional: an absent value initializes
to `0.0` separate blower draw because a Room AC's EER/CEER nameplate rating
already includes its fans, while a present value must be finite and
non-negative and overrides it. Initialization assigns the resolved value
unconditionally so re-initialization clears a prior override; central air
conditioners and heat pumps keep their configured fan power.

Every forced-air typed configuration (`CentralAirConditionerConfig`,
`RoomAcConfig`, `GasFurnaceConfig`, `ElectricFurnaceConfig`, and
`HeatPumpCommonConfig`, also reachable through typed equipment overrides)
carries an optional `design_airflow_m3_s` field in m3/s with SI
`DescribeFields` metadata. Initialization rejects an explicit value that
is non-finite or not positive, and rejects an explicit value below the
unit's own maximum primary-stage airflow by more than `1e-6` relative;
an absent value defaults to that own maximum.

When a heating and cooling unit share one air handler, `Dwelling` resolves
one `Q_design = max(Q_heat_max, Q_cool_max)` across primary heating and
cooling stages once from the final post-autosize, post-override merged
configs immediately before equipment construction. Backup capacity,
separate backup furnaces, and economizer outdoor-air flow are excluded.
Pairing uses only explicit physical identities:

- Paired HPXML heat pumps are matched one-to-one by the shared heat-pump
  system identifier (or the deterministic paired element token when a
  `<HeatPump>` omits `<SystemIdentifier>`).
- Programmatic heat-pump heater and cooler pairs are matched one-to-one by
  their shared explicit `compressor_pair_id` under the same ambiguity rules.
- A non-backup HPXML furnace and central air conditioner are matched
  one-to-one by their shared `DistributionSystem/@idref`.

Zone equality, equipment names, and sequence ranks are never used as
pairing evidence. Missing, unpaired, or ambiguous identities fall back to
each unit's own maximum airflow, and an explicit caller
`design_airflow_m3_s` always wins over the derived value. The derived
`design_airflow_m3_s` is immutable initialization config and adds no
checkpoint state.

Two mode-specific invariants hold across the step and both delivery
previews:

- **ER-only heating** uses the full primary heating design capacity
  (the primary-stage maximum `max(heating_capacities_w)`, never Stage 0
  and never backup capacity) multiplied by the part-load ratio for its
  airflow. `HeatingHPAndER` keeps the selected compressor stage airflow.
- **Economizer and coil entering air:** the outdoor-air economizer damper
  penalty stays the linear incremental term
  `oa_flow * fan_power_w_per_m3_s` (`linear_fan_power_w`), while the
  cooling coil's entering-air fan shaft heat routes through the cubic
  `fan_power_w`.

## Heat Pump

**Source**: `crates/hares-equipment/src/hvac/heat_pump/`

### Architecture

Heat pumps are split into separate heater and cooler components:
- **ASHPHeater / MinisplitHeater**: Heating mode (includes defrost, backup ER)
- **HpCooler**: Cooling mode (wraps `AirConditioner` with HP-specific overrides)

### Capacity & Performance Curves

Biquadratic curves for both capacity and EIR (Energy Input Ratio) at each speed stage:

```
value = c0 + c1*x1 + c2*x1² + c3*x2 + c4*x2² + c5*x1*x2
```

Where x1/x2 depend on mode:
- **Cooling**: x1 = coil entering wet-bulb (C), x2 = outdoor dry-bulb (C)
- **Heating**: x1 = zone dry-bulb (C), x2 = outdoor dry-bulb (C)

Speed control modes select stages within the load-to-setpoint inversion; the
control law itself is the same for all of them:

- **SingleSpeed**: one stage; part load is duty-scaled runtime at rated capacity
- **TwoSpeed**: two stages with setpoint and time switching plus
  alternating-stage protection
- **MultiSpeedInterpolated**: fractional brackets interpolate between adjacent
  stages
- **VariableSpeedIdeal**: continuous modulation solved on the stage ladder

On the ideal-capacity path, cooling `ControlSignal::IdealCapacity` is signed served-zone net sensible demand, inverted exactly across all six DX cooling classes for single-speed cycling, variable-speed ideal, and discrete multi-stage ideal modes (including coil SHR, economizer free-cooling credit, and blower plus outdoor-air fan shaft heat, with the cubic blower affinity law and the post-economizer compressor runtime fraction preserved). With static duct tiers the equipment recovers the pre-DSE demand through `pre_dse_capacity_w`; with the live dynamic duct model active it solves the served demand directly through the coupled duct forward and inverse equations, including per-stage airflow and no static DSE pre-division. Variable-speed ideal cooling solves the exact bracket root of `N(f) = request` with interpolated bracket capacity `T = b(f)` clamped to the capacity ceiling, covering free-cooling, capped, and DX-plus-economizer pieces and taking the lowest-stage root on a non-monotonic bracket; on an adjacent-stage bracket it blends coil SHR linearly across the bracketing stages (`(1 - f) * shr_lo + f * shr_hi`), blends full-on fan power linearly between stages, and computes compressor power from delivered total capacity times the interpolated stage EIR and curve EIR ratio (`total_capacity_w * stage_eir * eir_ratio`). Discrete multi-stage cooling brackets the request against current-condition curve-corrected stage net-sensible deliveries rather than gross coil capacities. Below Stage 0's reachable delivery it cycles Stage 0 with its PLF curve and fan draw. In discrete multi-stage ideal cooling, when the solver selects a full-on stage or an adjacent-stage bracket, delivered capacity and compressor power are extensive stage sums, cooling sensible ratio is capacity-weighted, fan power blends each stage's full-on draw, and continuous full-on operation applies with PLR, PLF, and RTF equal to 1.0 (without cycling degradation). Power is continuous across the Stage-0 delivery boundary for standard normalized PLF curves (`PLF(1.0) = 1.0`), and even for non-normalized synthetic curves (`PLF(1.0) != 1.0`) there is no downward power step across the full-on stage and bracket range. Requests above the ladder's reachable net-sensible maximum saturate at that maximum, including an interior bracket maximum when delivery is non-monotonic; full-on stage and bracket operation keep the same unity factors. Heating brackets against the post-defrost ladder, falling back to the pre-defrost ladder when a discrete defrost event or melt term leaves no post-defrost capacity, and nets any continuous resistive defrost element before sizing the coil (treating `PLR = 1.0` at the Stage-0 continuous-element ceiling `C_0_post + E_elem` as full-on with `PLF = 1.0`, keeping power continuous across that boundary for normalized PLF curves). When the compressor is available, emergency resistance in ideal mode compares the gross pre-duct-loss request against available heat at the selected operating point: post-defrost, startup-degraded, externally capped compressor delivery plus defrost zone heat, and for discrete multi-stage ideal heating also delivering fan heat (single-speed and `VariableSpeedIdeal` staging thresholds omit fan heat, though the residual backup equation subtracts fan heat generally). At full startup without external curtailment, an above-top request therefore tests against the top-stage ceiling; startup degradation, a compressor lockout, a zero-capacity ladder, or an external capacity limit can make backup necessary below the nameplate top stage. Every real HVAC class uses this solver-driven load-to-setpoint path at every timestep: the six DX cooling classes and the heat-pump heater (air-source, mini-split, ground-source, and water-source) route identically, as do the furnace, boiler, and baseboard heaters. A latched call starved of a current solver request runs the full-duty fallback uniformly across all speed modes (variable speed selects its top stage; discrete modes run full duty through their staging lockouts). Cooling increments `ideal_capacity_unsolved_steps` for these dispatch-starved steps, so starvation is counted, never silent. Heating intentionally engages from inside the thermostat deadband when an arrived request needs it, so the loop cannot deadlock behind the FSM's deadband; without an arrived request the deadband keeps the unit off. Cooling keeps its thermostat latch gate instead: it runs only on a latched call, and an arrived zero or wrong-sign request is an authoritative off step. The ideal-mode discrete behavior and its divergence from OCHRE are recorded as D-054 in [DIVERGENCES.md](../alignment/DIVERGENCES.md).

Full-load rated reporting reads the top stage of the ladder, not Stage 0. `CoolingCore::resolved_cooling_parameters` and `HeatPumpHeaterCore::resolved_parameters` publish the stage table's last capacity and EIR as `rated_capacity_w` and `rated_eir`, the same values surfaced by `Dwelling.resolved_model()["equipment"]` and `DwellingBlueprint.validate()`. The omitted-scalar stage-EIR fallbacks on the heat-pump cooler wrappers resolve from the same final stage. For a heat-pump cooler with no scalar cooling EIR and no explicit PLF curve, that fallback also supplies the SEER-derived PLF cycling coefficient used across both `MultiSpeedInterpolated` part-load operation and below-Stage-0 ideal-discrete cycling. Single-speed units are unchanged because their first and last stage coincide.

How HPXML declarations select these modes and the stage tables and curve families behind them is documented in [Efficiency Ratings and Multi-Speed Resolution](#efficiency-ratings-and-multi-speed-resolution).

### Part-Load Degradation

Quadratic EIR PLR curves per stage: `EIR_PLR = a + b*PLR + c*PLR²`

Startup ramp (Winkler 2009): exponential degradation over first ~5-6 minutes per stage; disabled for variable-speed. Winkler, J.M. (2009). "Development of a Component Based Simulation Tool for the Steady State and Transient Analysis of Vapor Compression Systems." Ph.D. dissertation, University of Maryland. https://drum.lib.umd.edu/handle/1903/9493

### Defrost Model (Heating Only)

Defrost weather is evaluated below `defrost_max_oat_c` (default 4.4445 C).
Continuous defrost activates when the compressor delivers positive heating
capacity; an already-running discrete event continues through its elapsed-time
phase. `DefrostControl` selects `OnDemand`, `Timed`, or `Disabled`;
`DefrostStrategy` selects `ReverseCycle` or `Resistive`. Typed and programmatic
configs default to `OnDemand`, while HPXML air-source heat pumps resolve the
EnergyPlus/OpenStudio-HPXML timed reverse-cycle policy (see below).

**OnDemand** (humidity-based):
- Defrost fraction = `1 / (1 + 0.01446/delta_humidity)`
- Coil outlet temp: `T_coil = 0.82*OAT - 8.589C`
- Capacity multiplier: `0.875 * (1 - time_fraction)`
- Power multiplier: `0.954 * (1 - time_fraction)`

**Timed** (DOE-2 / EnergyPlus):
- Fixed defrost fraction `defrost_time_fraction`, default `0.058333`
  (3.5 min/hr; EnergyPlus `Energy+.idd.in` and `OpenStudio.idd`)
- Capacity multiplier: `0.909 - 107.33*delta_omega`, clamped to `[0, 1]`
- Power multiplier: `0.90 - 36.45*delta_omega`, clamped to `[0, 1]`

**Disabled** applies neither multiplier and meters no defrost draw. The
defrost capacity multiplier is additionally scaled by
`defrost_capacity_reduction_factor` (default `1.0`).

Reverse-cycle defrost evaluates a shared EIR modifier in both `Timed` and
`OnDemand`. When `defrost_eir_coeffs` is absent, the modifier is the
OpenStudio-HPXML `Defrosteir` scalar `0.1528`. When six coefficients are
supplied they are a standard `Curve:Biquadratic` in `(wb, db)`,
`c0 + c1*wb + c2*wb^2 + c3*db + c4*db^2 + c5*wb*db`, with both inputs floored
at `15.555 C` and the result clamped non-negative; the inlet wet-bulb is
solved only when the curve has a nonzero wet-bulb coefficient (`c1`, `c2`,
or `c5`). The reverse-cycle draw is
`DefrostEIRFT * (rated_capacity_w / 1.01667) * time_fraction * runtime_fraction`
plus the fixed-power contribution (`defrost_power_w` for OnDemand and
`defrost_power_w * time_fraction` for Timed), and the melt term
`q_defrost_w = 0.01 * time_fraction * (7.222 - OAT) * (rated_capacity_w / 1.01667)`
is subtracted from delivered compressor capacity for First-Law conservation;
telemetry exposes the post-melt `hp_capacity_w`, the melt term `defrost_q_w`,
the defrost draw `defrost_extra_power_w`, and the unit's component and total
powers. Resistive defrost uses the configured
`resistive_defrost_capacity_w` (with `resistive_defrost_zone_fraction` as
cabinet leakage) and carries no reverse-cycle melt term.

**Discrete frost cycle**: `defrost_discrete_cycle` (default `true`) resolves
the time-averaged penalty into explicit zero-capacity `Defrosting` events of
`cycle_duration_s` (210 s default) on steps short enough to resolve the event
(`DefrostCycleTracker::resolves_event_at`); longer steps select the continuous
model and keep the tracker dormant. The Accumulating phase carries the bare
de-averaged frost derate (`0.875` for `OnDemand`, and
`(capacity_multiplier / (1 - time_fraction)).clamp(0.0, 1.0)` for `Timed`), and
the Defrosting event concentrates the continuous averaged defrost draw into its
window. Whenever `capacity_multiplier <= 1 - time_fraction` (which holds
unconditionally for `time_fraction <= 0.091`, including the EnergyPlus/OpenStudio
IDD default `0.058333` where `0.909 / (1 - 0.058333) = 0.9653 <= 1.0`), the
upper capacity cap never engages and fine-step discrete delivered heat converges
to the coarse-step continuous model. At elevated `time_fraction > 0.091` (such
as an explicit `0.166667` override) in dry winter air where
`capacity_multiplier > 1 - time_fraction`, the `1.0` physical ceiling prevents a
frosted coil from delivering above 100% of its frost-free steady capacity during
Accumulating steps, bounding the discrete cycle's average capacity at
`1 - time_fraction`. Compressor input-power de-averaging is shared by commit and
previews through `defrost_power_multiplier`: continuous steps use the mode
multiplier above, discrete `OnDemand` uses the bare `0.954`, discrete `Timed`
uses `power_multiplier / (1 - time_fraction)` with no upper clamp to `1.0` (so
high-duty fractions such as `0.166667` exceed unity in the accumulating phase
and compressor electricity still converges to the continuous model), and
`Disabled` uses `1.0`.

**HPXML policy**: an absent or `standard`
`SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/DefrostModelType`
resolves `air-to-air` and `mini-split` heat pumps to `Timed + ReverseCycle +
0.058333` with no curve (`0.1528`), insert-if-absent so explicit parameters
win and surviving the autosize rebuild. The multi-head mini-split composite
follows the same policy and keeps its continuous VRF default
`defrost_discrete_cycle = false`. `advanced` fails closed on air-source heat
pumps (`air-to-air` and `mini-split`), naming the XML path, `heat pump`, and
system id. For ground- and water-source heat pumps, HPXML leaves the typed
config at `DefrostConfig::default()` (`OnDemand`), while runtime construction
supplies `Disabled` for default `OnDemand` loop-source units and preserves
explicit non-`OnDemand` overrides (such as explicit `Timed`); typed and
programmatic `DefrostConfig::default()` stays `OnDemand`. ResStock
2025.1 single-speed heat pump IDFs carry `0.166667` because OpenStudio
`v3.9.0` hardcodes that value in contradiction of the EnergyPlus and
OpenStudio IDD defaults; callers matching those IDFs can set
`defrost_time_fraction = 0.166667` explicitly. See
[DIVERGENCES.md](../alignment/DIVERGENCES.md) D-053 for the measured impacts
and provenance.

### Crankcase Heater and Companion Interlock

**Source**: `crates/hares-equipment/src/hvac/crankcase.rs`, `crates/hares-equipment/src/hvac/heat_pump/`, `crates/hares-core/src/dwelling/companion_interlock.rs`

The crankcase heater is a standby resistive load that draws whenever
outdoor air is below the unit's threshold and the shared compressor is not
running:

```text
draw_w = 0                                           if rated_w <= 0 or OAT >= threshold
       = rated_w * curve(OAT) * (1 - max(heating_rtf, cooling_rtf))
```

`curve(OAT)` is the optional quadratic `c0 + c1*T + c2*T^2`, clamped
non-negative. The runtime fractions are the final post-duty,
post-demand-response, and post-`PowerLimit` values clamped to `[0, 1]`;
ER-only operation has zero heating runtime fraction and therefore keeps
the crankcase energized. During economizer free cooling, the delivered
cooling runtime fraction scales by the residual DX load fraction, so a
fully covered load reports zero compressor runtime fraction and keeps the
crankcase energized. The draw follows bus energization,
energized-fraction availability, nominal-draw accounting, and the
resistive `(V / V0)^2` voltage response, produces zero reactive power and
zero indoor sensible heat, and is not scaled by the served-zone
`space_fraction` while the unit is active (`space_fraction > 0.0`); a zero
`space_fraction` holds the unit in `Standby` and draws 0 W. It is reported
under `CRANKCASE_KW` (SI watts) and the
verbosity-8 `Crankcase Power (kW)` column; `MAIN_POWER_KW` and COP remain
compressor-only.

Ownership and defaults:

| Configuration | Owner | Default rated power | Default threshold | End use |
|---------------|-------|---------------------|-------------------|---------|
| Paired or heating-only ASHP | `HeatPumpHeater` | 50 W (or explicit HPXML watts) | 10.0 C | `HVAC_HEATING` |
| HPXML cooling-only ASHP | `HpCooler` | 50 W (or explicit HPXML watts) | 10.0 C | `HVAC_COOLING` |
| Paired or heating-only MSHP | `HeatPumpHeater` | 15 W (or explicit HPXML watts) | 0.0 C | `HVAC_HEATING` |
| HPXML cooling-only MSHP | `HpCooler` | 15 W (or explicit HPXML watts) | 0.0 C | `HVAC_COOLING` |
| Standalone central AC | `AirConditioner` | 50 W (or explicit HPXML watts) | 12.8 C direct, 12.78 C HPXML | `HVAC_COOLING` |
| Room AC | `RoomAC` | 0 W (explicit watts honored) | existing direct default | `HVAC_COOLING` |
| GSHP / WSHP | none | 0 W | disabled (`None`) | none |

A paired air-source heat pump leaves its cooler's crankcase draw at zero
so the load is never double counted. Direct `HeatPumpCoolerConfig`
construction likewise defaults to 0 W because that config cannot know
whether a paired heater owns the compressor; HPXML cooling-only resolution
supplies the table's rated watts explicitly. A directly constructed
cooling-only unit enables the draw with explicit `crankcase_heater_w`.
An air-source heat pump config marked `is_mini_split = true` takes the
mini-split crankcase defaults: the 15 W / 0 C heater rating on the heating
side, and the 0 C threshold on the cooler side. GSHP and WSHP
configurations stamp an explicit zero and reject explicit positive watts
fail-closed: HPXML resolution rejects at both resolution and
initialization, while programmatic positive GSHP/WSHP watts are rejected at
initialization. HPXML `<HeatPump>` accepts both
`<extension><CrankcaseHeaterPowerWatts>` and the direct
`<CrankcaseHeaterWatts>`; a present direct value takes precedence over the
extension value, and negative or non-finite values are rejected fail-closed.

`HeatPumpCommonConfig::compressor_pair_id` is the explicit physical
compressor-pair identifier shared by a heater and cooler. HPXML resolution
stamps the paired `<HeatPump>` system identifier on both sides (falling
back to a deterministic per-element pair token when `<SystemIdentifier>`
is omitted), while heating-only and cooling-only heat pumps leave it
unset. Programmatic non-overlapping defaults and single-mode units with no
overlapping unidentified opposite-axis unit accept
`compressor_pair_id = None`. When programmatic heat-pump heater and cooler
thresholds overlap (`cooling_min_oat_c < crankcase_threshold_c`), an
unmatched unit and an unidentified opposite-axis unit must carry explicit
matching `compressor_pair_id` values to pair them, or distinct identifiers
to declare separate physical compressors. Roster planning fails closed
when such an overlap lacks those identifiers, or when two heaters or two
coolers share the same identifier on the same axis. A matched pair is
exempt from the unidentified-overlap check. Distinct identifiers keep
genuinely separate overlapping single-mode heat pumps unpaired, and an
explicit half-pair (including after its partner is removed mid-run) remains
safe. Same-zone co-location is never inferred as pairing; zone equality,
names, ranks, and adjacency are ignored.

With default thresholds (cooling minimum outdoor air at or above the
crankcase activation threshold), the companion map is empty, equipment
execution order is unchanged, and the step pipeline does no extra work.
When a custom configuration overlaps, the paired cooler executes before
the heater in the thermal stage and its cooling group precedes the heating
group on the shared zone; `step_equipment_observed` forwards the cooler's
delivered compressor runtime fraction (zero on cooler step failure or
rollback) into the heater, which consumes and clears the transient
companion input at the start of `compute_step` so an early return cannot
leak it into a later step. `EnvironmentState` stays unchanged and
`load_state` resets both transient fields.

### Backup/Auxiliary Electric Resistance

Separate capacity + EIR stages with lockout logic:
- **Hard lockout**: ER disabled for configurable duration after setpoint raise
- **Soft lockout**: ER disabled while zone temp is rising (HP is winning), for the
  configured soft duration (`er_soft_lockout_time_s`, defaulting to the hard
  lockout's own value per OCHRE, where the stage is inert and the ER engages at
  the hard expiry; a soft time below the hard one clamps up to it)
- **Temperature lockout**: HP locked out below -17.78C; ER locked out at or above 4.44C
- **Supplemental threshold**: ER disabled when OAT > 21C

Dispatch depends on the control mode. In the solver-driven load-to-setpoint
path used at every timestep, the element fills the exact thermal residual
from the gross pre-DSE request
`gross_ideal_capacity_w = pre_dse_capacity_w(ideal_capacity_w, dse)`
(identical to `ideal_capacity_w` at unity DSE, `dse = 1.0`; with dynamic
ducts active the coupled duct inverse supplies the exact emergency-resistance
residual instead) after heat-pump capacity, indoor fan heat, and any
continuous or discrete resistive-defrost zone heat,
`backup_thermal_w = clamp(gross_ideal_capacity_w - hp_capacity_w - fan_power_w - defrost_zone_heat_w, 0,
backup_capacity_w)` and `er_capacity_w = backup_thermal_w + defrost_zone_heat_w`,
for every heat-pump type and every stage count;
`er_stages_on` reports the minimum stages whose combined rating covers that
fill (0 when the fill is zero) without quantizing the thermal output to a
stage boundary. Standalone direct-step evaluation before ideal routing
keeps a full-rated, all-stages backup fallback. ER-only
operation holds the compressor part-load factor at its neutral `1.0` and
reports `runtime_fraction = 0.0` with `cop = None`, since no compressor runs.

### Port Interactions

```mermaid
graph LR
    HP["Heat Pump"]
    HP -->|"sensible_gain_w × duct distribution"| TH["Thermal Port<br/>(Zone)"]
    HP -->|"compressor + fan + ER + crankcase"| EL["Electrical Port"]
```

- Heater: `ThermalCategory::HvacHeating`, routed through the duct distribution split (dynamic model or static DSE/unity tier)
- Cooler: negative sensible + latent via SHR split, `ThermalCategory::HvacCooling`
- Electrical (heater): compressor + fan + ER backup + crankcase heater + pan heater (MSHP), plus reactive power per [power-factor](./power-factor.md)
- Electrical (cooler): compressor + fan + crankcase heater (cooling-only ASHP/MSHP and standalone AC; zero for a paired heat-pump cooler), plus reactive power per the same rule

### Reactive Power

All heat pump types (ASHP, MSHP, GSHP, WSHP) carry `CoreCapabilities::REACTIVE` and report signed reactive power on port, CoreOutput, and telemetry. Reactive power is derived from the already-computed real power (the components' real draws evaluate their class rows' real polynomials at the actual bus voltage through the recorded deep-sag form, so the compressor and fan draws follow their rows at sag) and is computed **per component** (`crates/hares-equipment/src/hvac/reactive.rs`):

```
Q_total = Σ_c  P_c · tan(acos(pf_c)) · reactive_base_c(V)
```

| Component | pf | Source |
|-----------|----|--------|
| Compressor (heating) | 0.84 | Unit ZIP: class default (Hajagos & Danai 1998) or `"zip"` override |
| Compressor (cooling) | 0.96 | Unit ZIP: class default (Hajagos & Danai 1998) or `"zip"` override |
| Indoor blower / outdoor fan | 0.87 | `FAN_MOTOR_ZIP` (OCHRE fans row), or a `secondary_pf.fan` override |
| Ground/water-loop pump (GSHP/WSHP) | 0.84 | `LOOP_PUMP_ZIP` (PUMPS row), or a `secondary_pf.pump` override |
| ER backup, crankcase / base-pan heater, resistive defrost | 1.0 | Resistive, Q ≡ 0 by construction |

GSHP/WSHP heaters and coolers use the same compressor PF as their air-source counterparts (identical compressor motor class). Compressor PF is physics, not a control surface.

The per-component split eliminates the former ER-backup phantom-kvar artifact: with a folded whole-unit pf 0.84, a 10 kW resistive ER element was wrongly assigned `0.646 · P_ER` (~6.5 kvar) of reactive power during backup events. Now ER-active timesteps carry only the compressor + fan Q, compressor-only rows are unchanged (`Q/P = tan(acos(0.84))`), ER-only rows carry just the blower Q, and crankcase-only standby draws zero vars, matching real AMI signatures.

**Config semantics**: a user `"zip"` sidecar override (`pf`/`zq`/`iq`/`pq`) retargets the **compressor component only** (the component the class row describes); resistive components are always Q ≡ 0. A per-equipment `secondary_pf` override (`fan`/`pump`) instead retargets the matching secondary component's reactive row (only its `pf` changes; its real deep-sag response stays on the physical component row). Exception: the `pf = 0.0` sentinel (e.g. `ZipLoad::constant_power()`) disables reactive power for the whole unit, secondary components included. See [power-factor.md](./power-factor.md#hvac-all-types).

All typed HVAC equipment is covered by the class-defaults table in [power-factor.md](./power-factor.md).

### Control & Telemetry

**Capabilities**: `THERMAL_SETPOINT | THERMAL_SETPOINT_DELTA | DUTY_CYCLE | LOAD_FRACTION | POWER_LIMIT | MODE_OVERRIDE | DEMAND_RESPONSE | IDEAL_CAPACITY | MAX_CAPACITY_FRACTION | NON_HVAC_ZONE_INPUT`

**Telemetry**: `electric_kw`, `thermal_output_w`, `operating_mode`, `speed_index`, `defrost_active`, `cop`, `runtime_fraction`, `sensible_cooling_w`, `latent_cooling_w`, `shr`, `reactive_power_kvar`

---

## Multi-Head Mini Split

**Source**: `crates/hares-equipment/src/hvac/multi_head/`, `crates/hares-input/src/hpxml/multi_head.rs`, `crates/hares-input/src/zone_manifest/mini_split.rs`, `crates/hares-core/src/dwelling/autosize.rs`, `crates/hares-core/src/dwelling/roster.rs`, `crates/hares-output/src/metrics.rs`

The canonical `"Multi Head Mini Split"` class is one composite equipment instance that owns a single shared variable-speed outdoor condenser and `N >= 2` indoor heads bound to distinct conditioned indoor zones. Its descriptor reports `end_use` labelled by the active (or last non-off) mode (`HVAC_HEATING` or `HVAC_COOLING`): mode-sensitive `ByEndUse` broadcasts reach it only in that mode, while thermostat-setpoint broadcasts can address either served axis. It reports `thermostat_axes = Both`, `hvac_load_fraction = Some(1.0)`, and `is_dual_mode_hvac() = true`; its declared end uses are the static pair `HVAC_HEATING` and `HVAC_COOLING`. Heads are sorted once at construction by `(ZoneId, head_id)`, and every calculation, port deposit, telemetry write, residual attribution and checkpoint blob uses that canonical order, so declaration-order permutations produce bitwise-identical runs. Single-head mini-split, central air-conditioner and heat-pump classes are unchanged.

### Inputs and Assembly

HPXML represents a multi-head system as one standard outdoor `<HeatPump>` with `HeatPumpType = mini-split`, `CompressorType = variable speed` (or omitted for the existing four-speed mini-split fallback), outdoor capacities and efficiency ratings on the parent, optional parent `CoolingSensibleHeatFraction` and crankcase declarations, and the per-head declaration under the existing `<extension>` element:

```xml
<HeatPump>
  <SystemIdentifier id="MultiHead1"/>
  <HeatPumpType>mini-split</HeatPumpType>
  <CompressorType>variable speed</CompressorType>
  <CoolingCapacity units="Btu/hr">24000</CoolingCapacity>
  <HeatingCapacity units="Btu/hr">24000</HeatingCapacity>
  <AnnualCoolingEfficiency><Units>SEER2</Units><Value>20</Value></AnnualCoolingEfficiency>
  <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>10</Value></AnnualHeatingEfficiency>
  <extension>
    <MultiHeadMiniSplit>
      <ModePriority>MasterZone</ModePriority>
      <MasterHead idref="HeadLiving"/>
      <MinModeSwitchTimeSeconds>300</MinModeSwitchTimeSeconds>
      <CapacityAllocationPolicy>WaterFilling</CapacityAllocationPolicy>
      <PanHeaterWatts>150</PanHeaterWatts>
      <PanHeaterTempC>0</PanHeaterTempC>
      <PipingCorrectionFactorCooling>1.0</PipingCorrectionFactorCooling>
      <PipingCorrectionFactorHeating>1.0</PipingCorrectionFactorHeating>
      <IndoorHeads>
        <IndoorHead>
          <SystemIdentifier id="HeadLiving"/>
          <AttachedToZone idref="living"/>
          <CoolingCapacity units="Btu/hr">12000</CoolingCapacity>
          <HeatingCapacity units="Btu/hr">12000</HeatingCapacity>
          <RatedSHR>0.8</RatedSHR>
          <FanPowerWatts>30</FanPowerWatts>
          <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
          <Priority>1</Priority>
        </IndoorHead>
        <IndoorHead>
          <SystemIdentifier id="HeadBedroom"/>
          <AttachedToZone idref="bedroom"/>
          <CoolingCapacity units="Btu/hr">10000</CoolingCapacity>
          <HeatingCapacity units="Btu/hr">10000</HeatingCapacity>
          <RatedSHR>0.8</RatedSHR>
          <FanPowerWatts>25</FanPowerWatts>
          <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
          <Priority>2</Priority>
        </IndoorHead>
      </IndoorHeads>
    </MultiHeadMiniSplit>
  </extension>
</HeatPump>
```

`MasterHead` is valid only with `ModePriority = MasterZone`; `LoadPriority` is the default and `ZoneCountPriority` is the other arbitration value. `IndoorHead` requires a unique `SystemIdentifier/@id` and an explicit `AttachedToZone idref` naming a unique conditioned indoor zone; `RatedSHR` may come from the head or the parent `CoolingSensibleHeatFraction`; `FanPowerWatts` is required; delivery fractions default to `1.0` and must stay within the full-service rounding envelope. Absent parent or head capacities mark that axis pending autosizing. A non-full-service parent `FractionHeatLoadServed` or `FractionCoolLoadServed`, a parent `<MinimumCapacity>`, and a misplaced `<MultiHeadMiniSplit>` extension under a `HeatingSystem` or `CoolingSystem` all fail closed instead of being silently discarded. Absent extension elements keep the legacy single-head resolver path bitwise unchanged. Per-zone `HVACControl` profiles aggregate their setpoint reconciliation records in canonical head order and must agree on `hvac_controller` metadata; conflicting per-head controllers fail closed and a single building-level profile is read once.

`ZoneManifest` (`schema_version = 1`, unknown keys rejected) and synthetic TOML share the same `[[mini_split_systems]]` table. Each entry declares `equipment` (aliases `system_id`, `name`, `instance_name`) for the composite's unique identity, `outdoor` with `cooling` and `heating` axes, and `heads` as a list. Each outdoor axis declares exactly one of `rating` (optionally beside `rated_capacity_w`), `vrf_sys_curve`, or `multispeed_stages`; the remaining outdoor keys carry `piping_correction_factor_{cooling,heating}`, `mode_priority`, `min_mode_switch_time_s`, `capacity_allocation_policy`, `defrost`, `crankcase_heater_w`, `crankcase_max_temp_c`, `crankcase_capacity_curve_coeffs`, `pan_heater_w`, `pan_heater_temp_c`, `design_combination_ratio`, `cr_curve_{cooling,heating}`, `min_oat_compressor_cooling_c`, `max_oat_heating_c`, `num_compressors`, `heat_recovery`, `condenser_type`, `integrated_electric_backup`, `continuous_fan`, and the autosize flags. Each head declares `head_id`, `zone_key`, optional `heating_capacity_w` and `cooling_capacity_w`, `rated_shr`, `fan_power_w`, optional `airflow_m3_s`, the full delivery fractions, optional `setpoint` (`heating_setpoint_c`/`cooling_setpoint_c` may also be given directly), `deadband_c`, `priority`, and `latent_degradation_gamma`. The resolver materializes each entry into one `"Multi Head Mini Split"` spec with `zone_key = None` and ordered `head_zone_keys`, and fails closed on duplicate identity, unknown or non-conditioned/non-indoor zones, duplicate head ids or zones, partial fractions, invalid capacities, out-of-band setpoints, or conflicting setpoint fields. `hvac_bindings` rejects a composite; configure head zones through `[[mini_split_systems]]`. The programmatic blueprint builder accepts the same spec shape through `DwellingBlueprintBuilder::add_equipment_spec`.

Outdoor units with explicit `VrfSysCurve` curves are supplied through the typed manifest/programmatic configuration; HPXML v1 resolves rating-based outdoor axes to `MultispeedStages` through the existing defaults bridge. Python exposes the same configuration through `MSHPOutdoorUnit`, `MSHPHead`, and `MultiHeadMiniSplit` with typed read-back properties and stage summaries; see [python.md](../python.md#multi-head-mini-split-systems). Autosizing follows EnergyPlus `SizeVRF`: each head is sized from its zone's simultaneous design-day load with the existing heating/cooling oversizing factors, and an autosized outdoor axis takes the terminal sum `sum(head rated) / CR_design` with `CR_design` default `1.0` in `[0.50, 1.50]` and never divided by piping. Parent `<AutosizingLimits>` clamp the autosized outdoor unit capacity, not each head; combining them with an explicit outdoor axis and autosized heads fails closed. Actual post-capacity combination ratios are then validated in `[0.50, 1.50]`; resolved curves, bounds, stage EIRs, head SHRs, speed modes and PLF data survive the autosize rebuild bitwise. `MultiHeadStageTable` reports both outdoor axes (model kind, rated capacity/EIR, stage capacities and ratios, stage EIRs, speed-control mode, VRF curve summary, autosize provenance) and the ordered head summaries. `multi_head_stage_table` is available on both the blueprint and the built dwelling; an outdoor axis whose own capacity is pending shows empty stage capacities, `rated_capacity_w = 0.0` and `rated_eir = None` before the build and final capacities after autosizing, while head-only autosizing retains explicit outdoor stages and reports `0.0` pending head capacity placeholders. Overrides cannot rewrite the autosize provenance.

### Outdoor Performance Models

Two closed outdoor models share the same head allocation and metering path:

- **`VrfSysCurve` (`OutdoorPerformanceModel::VrfSysCurve`)** uses an EnergyPlus VRF-style rated capacity, rated EIR, `cap_ft` and `eir_ft` biquadratics over `(entering indoor air, outdoor air temperature)` with optional high-outdoor-temperature curves selected at `outdoor_temp_boundary_c`, cubic `eir_fplr_low` and optional `eir_fplr_high` (selected strictly when raw PLR exceeds `1.0`), quadratic `plf_fplr`, `min_plr`, and piping correction. Capacity-temperature curves are floored at `0.0`; EIR temperature and part-load curves are floored at `1e-6` after evaluation. EIR part-load cubics are validated by exact extrema over PLR `[0.0, 1.5]`, evaluation clamps `PLR_eval` to that domain, and the PLF quadratic is validated over `[0.0, 1.0]`.
- **`MultispeedStages` (`OutdoorPerformanceModel::MultispeedStages`)** uses `>= 3` non-decreasing stage capacities, stage EIRs, a continuous speed-control mode (`MultiSpeedInterpolated` default or `VariableSpeedIdeal`; single- and two-speed modes fail closed in v1), `plf_cd`, optional `min_plr`, and an optional typed `HvacCurveSetConfig`. Cooling SHR is governed per indoor head (`rated_shr`); outdoor curves accept temperature (`capacity_ft`, `eir_ft`) and part-load (`plf_fplr`) curves only, and `stage_shrs` or flow-fraction curves/bounds (`capacity_ff`, `eir_ff`, `ff_min`, `ff_max`) are rejected fail-closed. Per-stage capacities include the combination-ratio factor, stage `cap_ft`, defrost capacity multiplier and external capacity fraction. The staged request is `B = sum(active head Q_cap) / piping_factor`, with cooling `Q_cond_req = B` and heating `Q_cond_req = B * (1 + Q_defrost_load / Q_avail_top)`; operating request is clamped to `Q_op = min(Q_cond_req, Q_avail_top)` and `Q_min = max(Q_avail_stage0, min_plr * Q_avail_top)`. At or above `Q_min` the controller brackets stages and blends EIR/EIRFT with `RTF = 1`; below `Q_min` it cycles Stage 0 with its PLF curve and `RTF = min(1, C / PLF)`. Initialization emits one consolidated warning per axis when residential single-split mini-split curves act as the multi-head inverter proxy rather than manufacturer VRF system curves.

Combination ratio `CR_m = sum(head rated_m) / outdoor_rated_m` is validated fail-closed against the HARES residential engineering envelope `[0.50, 1.50]`; a ratio in `(1.30, 1.50]` emits one initialization advisory warning. The optional combination-ratio correction curve applies only when supplied and `CR >= 1.0`: the declared input domain must contain `CR`, the finite cubic is evaluated, the curve's own declared optional output limits apply (any `output_max` must be `>= 1.0`, with no universal `1.2` default), and the Raustad/Engineering Reference lower floor `max(1.0, value)` is then applied. The named DOAToVRF presets carry their own limits (`[1.0, 1.2]` cooling, `[1.0, 1.023]` heating) and reproduce the reference witnesses `1.1145835` and `1.011898` at `CR = 1.3`. A domain miss fails closed; a lower-clamp activation or a unity-point deviation larger than `0.05` emits one bounded diagnostic warning. The correction scales available outdoor capacity only, never rated compressor power.

`min_plr` precedence is explicit configuration first; otherwise a custom stage table uses its lowest/top capacity ratio when below `1.0`; otherwise the fallback is `0.25`, a documented HARES MSHP policy default rather than a universal EnergyPlus default.

### Per-Step Physics, Allocation, and Metering

Each timestep evaluates the composite deterministically into pre-allocated head scratch and commits state and ports only after every stage succeeds:

1. **Head controls and ideal targets.** Each head resolves its schedule, runtime setpoints, overrides and thermostat FSM; every calling head publishes an `IdealTarget { zone, target_c, axis }`. `SolverFeedbackActor` solves all active zone targets jointly, fails closed if a calling head receives no `IdealCapacityForZone` signal or the solver omits a requested zone, and refuses the multi-target path on a single-zone solver.
2. **Fan-aware coil solve.** For each active head, heating capacity solves `Q + F(Q) = D` in closed form with `F(Q) = P_fan * Q / Q_head_max`; cooling capacity solves `Q * SHR(Q) - F(Q) = D` by at most 40 bounded bisection iterations on `[0, Q_head_max]`, with tolerance `max(1e-6 W, 1e-9 * D)` and a `1e-5 W` monotonicity jitter allowance around the coil SHR solve. Endpoint saturation leaves the remainder in unmet demand. At off-nominal voltage, the fan-heat term uses the same voltage-scaled served fan power as the fan meter.
3. **Mode arbitration and reversal lock.** Original sensible heating and cooling demands (before SHR inflation) determine the desired outdoor mode. `LoadPriority` compares summed sensible demand, `ZoneCountPriority` compares calling head counts, and `MasterZone { master_head_id }` follows the named head with zero demand selecting `Off`; exact positive ties resolve to the lowest canonical `(ZoneId, head_id)` calling head. A global mode override supersedes arbitration; bus outage, unavailable periods, zero load fraction, zero power limit and zero capacity fraction force `Off`. The reversal lock defaults to `300 s`, is validated in `[0.0, 3600.0]` (`0.0` disables it for EnergyPlus parity), advances once in `step()` and continues while `Off`, enters `Off` immediately without resetting the timer, restarts the same non-off mode immediately, resets only when an actual `Heating <-> Cooling` reversal commits, and holds the previous mode when it still has demand else holds `Off` while locked. Heads on the losing mode are mode-suppressed: zero delivery and full original sensible demand recorded as unmet.
4. **Entering air and shared defrost.** Load-weighted entering dry-bulb and wet-bulb temperatures come from pre-outdoor-limit coil requests of active-mode heads. The shared outdoor defrost uses the `VrfEnergyPlus` power model: on-demand `M_cap = 0.875 * (1 - f)` and `M_power = 0.954 * (1 - f)`; timed `M_cap = clamp(0.909 - 107.33 * delta_omega, 0, 1)` and `M_power = clamp(0.90 - 36.45 * delta_omega, 0, 1)`, with the `[0, 1]` clamps as HARES safety guards; the configured `capacity_reduction_factor` multiplies the active defrost capacity multiplier in both continuous and discrete phases. The legacy fixed-power term is not part of this model, so `defrost_power_w` must be `0.0`. Resistive defrost zone heat leakage is not modelled: `resistive_defrost_zone_fraction` must be `0.0` and any positive value fails closed. Continuous defrost is the `VrfSysCurve` default. HPXML-resolved multi-head mini-splits follow the shared air-source HPXML `DefrostModelType` policy (absent/`standard` -> `Timed + ReverseCycle + 0.058333` with `defrost_discrete_cycle = false`; `advanced` fails closed), while programmatic and manifest defaults use continuous `OnDemand` (`defrost_default_vrf()`). The optional discrete `DefrostCycleTracker` extends the shared cycle to coarse timesteps; it advances once in `step()` and, between events, de-averages the weather derate onto the non-defrost active fraction (`capacity = 0.875 * capacity_reduction_factor` and `power = 0.954` for `OnDemand`; `capacity = clamp(M_cap / (1 - f), 0, 1) * capacity_reduction_factor` and `power = max(M_power / (1 - f), 0)` for `Timed`), which is a HARES extension rather than EnergyPlus event-level parity.
5. **Outdoor evaluation.** For `VrfSysCurve`, `CAPFT` and `EIRFT` evaluate at the entering air and outdoor temperature; available capacity is `rated * f_cr * CAPFT * M_cap` on heating and `rated * f_cr * CAPFT` on cooling, then effective capacity is `Q_eff = Q_avail * F_max`. Pre-cap raw PLR is `(sum Q_cap / piping_factor) / Q_eff` (heating multiplied by `1 + Q_defrost_load / Q_eff`), never clamped before high-curve selection. For positive raw PLR, `C = min(1, PLR_raw / min_plr)`, `PLR_eval = clamp(PLR_raw, min_plr, 1.5)`, `PLF = clamp(plf_fplr(C), 0.7, 1.0)` and `RTF = min(1, C / PLF)`; `eir_fplr_high` is chosen strictly when raw PLR exceeds `1.0`, otherwise `eir_fplr_low`. Compressor power is `rated * rated_eir * CAPFT * EIRFT * EIRFPLR(PLR_eval) * RTF * M_power` (no `f_cr` factor) and defrost power is its base draw times `RTF`. Non-finite available capacity fails closed; zero effective capacity reports full unmet demand and no compressor power. It reports `Off` mode only when real electrical, reactive, and thermal flows are all zero; parasitic draw keeps the requested mode active. External `PowerLimit` scales capacity, active draw and `RTF` before allocation, with a post-allocation active-plus-fan closure that scales allocated delivery, active draw and `RTF` before final head SHR and unmet residuals are evaluated.
6. **Head allocation.** `WaterFilling` (default, exact EnergyPlus `LimitCoilCapacity`) equalizes the allocated ceiling across active heads, `PriorityOrder` allocates in `(priority, ZoneId, head_id)` order, and `ProRata` scales all active requests proportionally. Every policy satisfies `0 <= Q_del_i <= Q_cap_i` and `sum(Q_del_i) = min(sum(Q_cap_i), available)`.
7. **Delivery and unmet residuals.** Final head delivery evaluates the fan-aware sensible output (and cooling SHR with optional Henderson-Rengarajan cycling latent degradation at the shared `RTF`), deposits per-zone thermal and humidity ports in canonical order, and records exact net-sensible unmet heating and cooling demand.
8. **Parasitics, voltage and residual attribution.** One outdoor crankcase heater (`15 W` default, `0 C` threshold, optional quadratic temperature factor, scaled by `(1 - RTF)`) and one condensate pan heater (`150 W` default, `0 C` threshold, configurable to `0 W`, not `RTF`-scaled) run when the outdoor temperature is below threshold and the bus is energized, scaled by the resistive `V_pu^2` and availability fraction. Compressor ZIP, per-head fan ZIP, voltage scaling and reactive power are evaluated once. Shared active power (`compressor + defrost`) attributes by delivered coil share, falling back to rated capacity across active-mode calling heads during a zero-delivery discrete defrost event. Shared standby power (`crankcase + pan`) attributes by rated capacity across all heads in the last non-off mode (heating before any active step), including mode-suppressed heads. Per-head fans are directly owned. In each shared group, active weights receive their share and the last canonical positive-weight head `k*` receives the residual `max(0, meter - prefix)` for real power (signed residual for reactive); inactive heads receive exact `0.0`. The system meter is the sum of head attributed powers; the same `f64` bits go to the single electrical port and `CoreOutput`, per-head electric sums close on the meter within `1e-12 W`, and `CoreOutput` thermal output equals the signed sum of per-zone thermal output. The end-use electric channels split the meter exactly: an active non-off mode books the whole meter to its active channel and exact `0.0` to the inactive channel, and standby books to the last non-off channel.
9. **Atomic commit.** Port deposits and state commit happen only after all staged values validate finite; any failure before commit leaves composite state and ports untouched.

### Controls, Metrics and Persistence

The composite declares `ZONE_SCOPED_CONTROL` plus `IDEAL_CAPACITY`, `THERMAL_SETPOINT`, `THERMAL_SETPOINT_DELTA`, `MODE_OVERRIDE`, `DUTY_CYCLE`, `LOAD_FRACTION`, `POWER_LIMIT`, `DEMAND_RESPONSE`, `MAX_CAPACITY_FRACTION` and `NON_HVAC_ZONE_INPUT`. Zone-scoped signals (`ZoneThermalSetpoint`, `ZoneThermalSetpointDelta`, `ZoneModeOverride`, `IdealCapacityForZone`) address one head zone; an end-use broadcast reaches only the composite serving that zone, not other composites. Unscoped `IdealCapacity`, `ThermalSetpoint` and `ThermalSetpointDelta` are rejected as ambiguous. Global `ModeOverride`, `ModeOverrideRelease`, `DutyCycle`, `LoadFraction`, `PowerLimit`, `DemandResponse` and `MaxCapacityFraction` apply to the shared outdoor unit. The dwelling's per-zone setpoint telemetry and `zone_metric_specs` read each head's setpoint pair and service; `verify_per_zone_thermal_consistency` checks every bound zone's HVAC port delta against `per_zone_thermal_output_w` (including mode-suppressed heads) and skips only failed equipment.

The composite exposes its declared `hvac_controller` metadata through `Equipment::hvac_controller`, rejects active remote demand response when the declared controller is not addressable, and applies a controller switching-band update to every head after validating it against each head's current setpoint gap; a metadata-only update preserves heterogeneous per-head bands. Named and broadcast active DR against a non-addressable composite fail closed (named validation rejects it; broadcast skips it as expected non-delivery).

Recording and metrics treat the composite as one `"Multi Head Mini Split"` equipment meter with two declared end uses: the catalogue emits separate `HVAC Heating` and `HVAC Cooling` aggregate columns and both `hvac_heating_cop` and `hvac_cooling_cop` wire from the matching channels, while the sum of the two channels equals the equipment meter. When any roster equipment declares dual-mode HVAC, the catalogue also defines the per-zone nullable columns `"Multi-Head HVAC Electric Power - {label} (W)"`, `"Multi-Head Unmet Heating - {label} (W)"` and `"Multi-Head Unmet Cooling - {label} (W)"` at minimum verbosity 9 (so no preset gains them; explicit named/pattern selection or metrics may read them). Multi-head zones populate the five optional `ZoneMetrics` fields `hvac_electric_kwh`, `hvac_heating_delivered_kwh`, `hvac_cooling_delivered_kwh`, `unmet_heating_kwh` and `unmet_cooling_kwh`; single-head and legacy zones leave all five `None` and omit them from serialized metrics. Their accumulator state (`hvac_electric_j`, `unmet_heating_j`, `unmet_cooling_j`) is persisted in `ZoneMetricAccumulatorSnapshot`, validated finite and non-negative on restore, and the plan evolution check pins the optional zone slots.

The composite's equipment-local checkpoint blob is `MULTI_HEAD_MSHP_CHECKPOINT_VERSION = 2` inside the existing `EquipmentStateCheckpoint.blob`. It carries the canonical `(ZoneId, head_id)` topology fingerprint, outdoor mode/reversal timer/pan-heater/defrost tracker, sticky controls and DR countdown, the persisted HVAC controller metadata, shared `rtf`/`plr`, last committed mode and power/thermal values, and per-head thermostat, configured band, setpoint/override, delivery, metered power and unmet state in canonical order; scratch buffers and pending ideal requests are excluded. Decode and validation run over the whole blob before any field mutates: version mismatch, topology mismatch, impossible outdoor-mode enum combinations, finite/bounds violations or malformed defrost state fail closed with a typed equipment error naming the equipment instance and head, leaving the composite unchanged. A full-dwelling restore reproduces subsequent frames, per-zone metrics and first post-restore ideal capacities bitwise mid-reversal and mid-defrost.

### v1 Fail-Closed Boundaries

The composite fails closed before mutation when any v1 invariant is violated: fewer than two heads, duplicate head ids or zones, unknown or non-conditioned or non-indoor head zones, a head zone shared with another conditioning system (including the sequential-allocation roster guard), delivery fractions outside `[1.0, 1.01]` on either axis, scalar `zone_key` or `zone_id` binding on the composite, missing typed configuration, `hvac_bindings` naming a composite, more than one compressor, simultaneous heat recovery, a non-air-cooled condenser, integrated electric backup, a continuous-fan contract, single- or two-speed stage modes, fewer than three outdoor stages, `stage_shrs` or flow-fraction curves/bounds on a multi-head axis, a positive `resistive_defrost_zone_fraction`, a nonzero `defrost_power_w`, non-finite or out-of-range capacities/curves/PLF, actual or design combination ratio outside `[0.50, 1.50]`, missing `MasterHead` under `MasterZone` or `MasterHead` outside it, unknown HPXML/manifest extension keys, conflicting parent and head zones, non-full-service parent load fractions, parent `<MinimumCapacity>`, unsupported compressor types or backup heating on an HPXML multi-head heat pump, conflicting per-head controller declarations, contradictory autosize flags, unscoped control signals, unknown zone-scoped signals, missing ideal-capacity dispatch for a calling head, and missing solved zone capacity. Live add and replace of a composite fail closed with `HaresError::Equipment` before staged mutation; removing an installed composite remains supported even after recording starts (frozen multi-head zone metrics metadata and slots are preserved), and the blueprint builder may add a composite before freeze.

## Furnace

**Source**: `crates/hares-equipment/src/hvac/furnace.rs`

### Variants

- **ElectricFurnace**: Resistance heating with configurable EIR (unity EIR is 100% efficient)
- **GasFurnace**: Combustion heating with AFUE efficiency. The burned fuel
  is configurable (`fuel_type`): natural gas, propane, oil, wood, coal, or
  wood pellets; the electric and no-fuel variants are rejected.

### Internal Model

- Single-stage rated capacity
- Gas: `thermal_output = fuel_input * AFUE` (flue losses implicit in AFUE)
- Electric: `thermal_output = electrical_input / eir`
- Fan power from `<FanPowerWattsPerCFM>` (converted to the SI
  `fan_power_w_per_m3_s` field), then `<FanPowerWatts>`, then the average
  watts from `<ElectricAuxiliaryEnergy>` over 2080 h, then the
  `0.365 W/CFM` default
- Fan power proportional to heating duty
- **Reactive power**: Gas furnace blower fan PF 0.87 (FAN class in [power-factor.md](./power-factor.md)). Electric furnace is per-component: element PF 1.0 (Q≡0, resistive) + blower fan PF 0.87, Q equals the blower component alone

### Input Mapping

An HPXML `ElectricResistance` heating system with a `<DistributionSystem>`
reference resolves as an `Electric Furnace`, so its declared forced-air
ducts and supply fan are modeled; without a distribution system it remains
the ductless `Electric Baseboard`.

### Port Interactions

```mermaid
graph LR
    F["Furnace"]
    F -->|"capacity × duty × duct distribution"| TH["Thermal Port<br/>(Zone)"]
    F -->|"rated × EIR × duty + reactive"| EL["Electrical Port"]
    F -->|"fuel consumption"| FU["Fuel Port<br/>(configured combustion fuel)"]
```

**Telemetry**: `electric_kw`, `thermal_output_w`, `operating_mode`, `supply_air_temp_c`

---

## Boiler

**Source**: `crates/hares-equipment/src/hvac/boiler.rs`

### Variants

- **ElectricBoiler**: Resistance heating
- **GasBoiler**: Combustion with optional condensing mode. The burned fuel
  is configurable (`fuel_type`): natural gas, propane, oil, wood, coal, or
  wood pellets; the electric and no-fuel variants are rejected.

### Combustion Model (Gas)

- Efficiency as biquadratic function of PLR and return water temperature
- Condensing mode: different EIR curve coefficients for better low-load performance

### Circulation Pump

Both boilers model a hydronic circulation-pump electric draw from the shared `fan_power_w` config field (0 W when unspecified; HPXML `<extension>/<FanPowerWatts>`). The pump runs whenever the boiler delivers heat, scaled by the step's duty cycle (the electric boiler's `duty`, the gas boiler's `plr`) at every timestep, with no 300 s discontinuity.

### Port Interactions

- **Hydronic loop**: supply/return temperatures, mass flow rate, FluidType (Water/Glycol)
- **Electrical**: element (electric boiler) plus pump power, reactive per [power-factor.md](./power-factor.md)
- **Fuel**: the gas boiler's combustion fuel input, carrying the configured `fuel_type`
- **Thermal**: parasitic losses to zone

**Reactive power**: Gas boiler circulation pump PF 0.84 (PUMPS class, primary component). Electric boiler is per-component: element PF 1.0 (Q ≡ 0, primary) + circulation pump PF 0.84 (`LOOP_PUMP_ZIP` secondary component).

**Telemetry**: `electric_kw`, `thermal_output_w`, `operating_mode`, `supply_temp_c`, `return_temp_c`, `reactive_power_kvar`, `pump_power_kw` (electric boiler)

---

## Air Conditioner

**Source**: `crates/hares-equipment/src/hvac/air_conditioner.rs`

### Variants

- **Central AC**: 400 CFM/ton default (ResStock/OCHRE calibrated)
- **Room AC**: 320 CFM/ton default, with `fan_power_w_per_m3_s` defaulting to `0 W/(m^3/s)` (`FAN_KW` and `FAN_HEAT_W` zero unless explicitly overridden)

### Psychrometric Coil Model

Uses the Apparatus Dew Point (ADP) method:
1. Bypass factor: `BF = exp(-Ao / mass_flow_rate)`
2. Iterative fixed-point solver for ADP temperature
3. Supply air: `T_supply = T_adp + BF * (T_entering - T_adp)`
4. SHR from enthalpy comparison at inlet, ADP, and outlet conditions

### Steady-State SHR and Multi-Speed Blending

SHR is an intensive coil property evaluated once per step at the bracket's
pre-startup, pre-part-load, pre-economizer steady full-on stage capacity,
paired with that stage's matching airflow, its own coil `Ao`, and the
post-fan-shaft-heat entering dry-bulb and humidity ratio. It is
independent of the delivered part-load capacity, startup ramp, and
economizer free-cooling credit, all of which scale the delivered sensible
and latent split afterwards:

- Delivered split: `sensible = delivered_capacity * SHR`,
  `latent = delivered_capacity - sensible`.
- Discrete stage: the selected stage is solved at its own full-on
  capacity and airflow.
- Fractional multi-speed bracket (`speed_frac > 0` between two distinct
  stages): the low and high stages are solved independently at their own
  full-on capacity, airflow, and `Ao`:
  - **Ideal discrete multi-stage cooling** (`blend_discrete_stage_capacity_weighted`):
    the delivered sensible capacity is the extensive stage blend, so the
    effective SHR is capacity-weighted,
    `SHR = ((1 - f) * C_lo * SHR_lo + f * C_hi * SHR_hi) / ((1 - f) * C_lo + f * C_hi)`
    (EnergyPlus `DXCoils.cc:13300-13364`).
  - **`VariableSpeedIdeal` fractional brackets**: the SHRs blend linearly,
    `SHR = (1 - f) * SHR_lo + f * SHR_hi` (EnergyPlus
    `DXCoils.cc:13286`, OCHRE `HVAC.py:485-510`).
  In both cases, the diagnostic supply temperature, apparatus dew point,
  and bypass factor blend linearly as `(1 - f) * X_lo + f * X_hi`,
  preserving endpoint continuity while delivered cooling depends solely
  on the blended SHR. The already-evaluated per-stage curve multipliers
  are reused, so the blend makes no extra curve calls and allocates
  nothing.
- Zero delivered capacity (a latched hold or a full economizer
  free-cooling credit): the coil solver is skipped, `SHR = 1.0`, the
  supply temperature, apparatus dew point, and entering dry-bulb coincide,
  and `bypass_factor` is set to `1.0`.

Residential DX cooling in HARES runs a cycling-AUTO fan: the blower runs
with the compressor, so no constant-fan latent-degradation correction
applies. The constant-fan Henderson-Rengarajan (1996) model, which
EnergyPlus applies only to continuous-fan operation
(`DXCoils.cc:9965-9972`), was removed as unreachable here.

### Port Interactions

- **Thermal**: negative sensible (cooling) + latent, routed through the duct distribution split
- **Electrical**: compressor + fan + crankcase heater (zero on a paired heat-pump cooler), plus reactive power per [power-factor.md](./power-factor.md)

**Reactive power**: per component (`hvac::reactive`): compressor PF 0.96 (HVAC_COOLING class, or `"zip"` override), fan PF 0.87, crankcase heater resistive (Q ≡ 0). Same component PFs across Central AC, Room AC, ASHP/MSHP/GSHP/WSHP cooler; GSHP/WSHP coolers add their loop pump at PF 0.84 (PUMPS class).

**Telemetry**: `electric_kw`, `sensible_cooling_w`, `latent_cooling_w`, `shr`, `cop`, `runtime_fraction`, `reactive_power_kvar`

---

## Thermostat

**Source**: `crates/hares-equipment/src/hvac/thermostat.rs`

### State Machine

Three states: `Heating`, `Cooling`, `Deadband` (default)

### Deadband Logic

Asymmetric offset (OCHRE default 0.2):
- Turn-on = `setpoint - hvac_dir * hysteresis * (1 - offset)`
- Turn-off = `setpoint + hvac_dir * hysteresis * offset`
- Minimum separation: `min_setpoint_gap_c()`, the smallest
  `cooling - heating` that prevents simultaneous heating and cooling
  eligibility. With the threshold convention above, the heating turn-off
  edge meets the cooling turn-on edge when
  `cooling - heating = (2 * offset - 1) * hysteresis`; for `offset <= 0.5`
  that bound is non-positive, so any non-inverted pair prevents
  simultaneous heating and cooling eligibility and the minimum gap is `0`
  (at the OCHRE default offset 0.2 it is `0`), and for `offset > 0.5` the
  pair must be separated by at least `(2 * offset - 1) * hysteresis`. A
  runtime `ControlSignal::ThermalSetpoint` carrying its own `deadband_c`
  validates against that explicit band instead.
- Reconciliation: an HPXML pair whose cooling setpoint sits below its heating
  setpoint in a given hour (a strict inversion, OpenStudio-HPXML's own
  acceptance) does not fail and is not widened to a fixed band: both axes of
  that hour move to the exact midpoint `0.5 * (heating + cooling)` across the
  weekday and weekend profiles, and the dwelling records a
  `SetpointReconciliation` diagnostic. Equal and non-inverted pairs (however
  narrow) pass through verbatim.
- Cross-tier diagnostics: the thermostat FSM counts a
  `cross_tier_deadband_events` health event only when the resolved pair's
  separation falls below `min_setpoint_gap_c()` (or the active explicit
  band), never on a valid narrow pair.

### Setpoint Sources (Priority Order)

1. Runtime override (control signal, sticky)
2. Schedule (per-timestep CSV or 24-hour daily profile)
3. Static base setpoints

Minimum cycle time prevents rapid cycling via `last_mode_switch_at` timestamp.
The typed setpoint block carries the HVAC configuration keys for the lockout
holds: optional `min_cycle_time_s` (default 60 s; nonzero values below the
timestep clamp up to it and values above 3600 s fail validation), `min_on_time_s`,
and `min_off_time_s` seconds. The on and off holds default to disabled. All
three reject negative or non-finite values at equipment initialization.
`Ideal HVAC` shares the setpoint block but leaves its thermostat untouched, so
initialization rejects any configured (non-`None`) lockout hold on that class
instead of accepting an inert setting.

### Replacement Continuity

Every thermostat-owning HVAC class supports `StateTransferPolicy::Preserve`
(Rust) and `replace_equipment(..., transfer_state=True)` (Python). A
replacement carries the donor's live thermostat setpoints, scheduled and
runtime setpoint tiers, setpoint schedules with their mutable positions, and
resolved setpoint provenance on the axes both donor and replacement serve; an
axis the donor does not serve keeps the replacement's configured setpoint
state. The replacement keeps its own configured thermostat band,
`min_on_time_s`, and `min_off_time_s`; its elapsed anti-short-cycle, defrost,
startup, speed-staging, and electric-resistance lockout timers, its sticky
control/demand-response state, external capacity-fraction cap, disabled-speed
state, and stale operational telemetry reset to the freshly initialized
baseline, its thermostat mode starts in `Deadband`, and its immediate
telemetry snapshot is finite. Thermal solver state and humidity ratios belong
to the dwelling solvers and are unchanged by the replacement.
A transferred runtime event band must fit the replacement thermostat's
`ThermostatBandClass`, and the preserved setpoint pair must satisfy the
replacement's required minimum gap: a single-axis replacement reconciles its
unserved static partner axis to that gap, while a dual-axis replacement fails
closed on a narrow merged pair. Incompatible state fails closed before the
roster commits, leaving the dwelling bitwise unchanged.

---

## Dehumidifier

**Source**: `crates/hares-equipment/src/hvac/dehumidifier.rs`

### Operating Model

- On/off based on relative humidity deadband (default +/-0.0125 around target, a 2.5% total band)
- Biquadratic performance curves for water removal (CAP-FT) and energy factor (EF-FT) vs (zone dry-bulb, RH fraction): the raw Winkler (2011) map OpenStudio-HPXML applies to a standalone `ZoneHVAC:Dehumidifier:DX` unit (NREL/TP-5500-52791, Table 10). The runtime evaluates the curves raw, with no rated-point division: the operating capacity is `rated_capacity * fraction_served * CAP_FT(T, RH)`, the delivered moisture is that capacity times `PLR`, and the operating energy factor is `rated_EF * EF_FT(T, RH)`.
- Integrated energy factor: when only `integrated_energy_factor` is supplied, the unit's product class (`dehumidifier_type`, `portable` or `whole-home`) selects the 10 CFR 430 Appendix X1 test condition (65 F or 73 F at 60 % RH). The raw Winkler curve value at that condition divides the rated capacity and the energy factor, so a later step at the test condition recovers the stated rating; this matches OpenStudio-HPXML's `convert_dehumidifier_ief_to_ef`. An explicit `energy_factor` takes precedence, and an IEF-only rating with no product class fails closed. The off-cycle parasitic draw is never inferred from IEF (the OpenStudio-HPXML composite-rating approximation).
- Part-load factor: `PLF = 0.90 + 0.10 * PLR`, clamped to `[0.7, 1.0]`, and `RTF = PLR / PLF` (OpenStudio-HPXML `DXDH-PLF-fPLR`), modelling single-speed cycling loss.
- Compressor operating limits: `[10.0, 40.0] C` inlet dry-bulb, inclusive; outside the band the unit locks out. The `min_operating_temp_c` and `max_operating_temp_c` config fields are three-state: omitted applies the default limit, an explicit `null` in JSON or programmatic config disables the lockout on that side, and a number overrides the limit.
- Thermodynamic cutoff: a finite non-positive CAP-FT or EF-FT curve output, or a zero served-load fraction, stops the unit for the step (zero water, zero latent, `PLR = RTF = 0`, `PLF = 1.0`) while preserving the off-cycle parasitic draw and the humidistat hysteresis. A finite non-positive curve shutoff warns once per initialization.
- Non-finite zone temperature, RH, bus voltage, or curve output fails the step closed with `HaresError::InvariantViolation` before any port or state commit.

### Thermal Effect

- Latent removal: `Q_lat = water_removal_kg_s * latent_heat_vaporization`
- Sensible: dehumidifier heats zone (motor/fan dissipation + latent recovery)
- Net: dehumidification + heat input (cooling system may be needed to offset)
- Core output: `CoreOutput.flows.latent_cooling_w` publishes `-latent_removal_w` (canonical `0.0` while inactive and immediately after checkpoint restore before the next step runs); `thermal_output_w` and `sensible_cooling_w` stay `None` because the unit adds net sensible heat and declares no thermal capability.

**Telemetry**: `water_removal_l_day`, `electric_power_w`, `latent_removal_w`, `reactive_power_kvar`

**Reactive power**: PF 0.96 (HVAC_COOLING class; compressor behaves like a cooling compressor per [power-factor.md](./power-factor.md)). Deliberately whole-unit, not per-component: the dehumidifier is a sealed appliance whose energy-factor model never splits the small internal fan from the compressor.

---

## Electric Baseboard

**Source**: `crates/hares-equipment/src/hvac/baseboard.rs`

Simple resistive heating: `thermal_output = electrical_input / eir` (unity EIR is 100% efficient), no capacity curves, no duct losses (`duct_dse = 1.0` always). Direct zone heating; the declared load fraction is consumed by the sequential plan and, on the legacy scalar path, by autosizing, not by the step (see [Sequential HVAC Load Allocation](#sequential-hvac-load-allocation)).

**Reactive power**: PF 1.0 (RESISTANCE class), Q=Some(0.0), pure resistive element per [power-factor.md](./power-factor.md).

**Telemetry**: `electric_kw`, `thermal_output_w`, `operating_mode`, `reactive_power_kvar`

---

## Coil Physics

**Source**: `crates/hares-equipment/src/hvac/coil_physics.rs`

Shared psychrometric cooling coil solver used by AC and heat pump cooler:
1. Mass flow rate from volume flow and moist air density
2. Bypass factor from coil Ao effectiveness
3. Iterative ADP solution via enthalpy balance
4. SHR calculation from inlet/outlet/ADP enthalpies

---

## Duct Distribution

**Source**: `crates/hares-equipment/src/hvac/duct_distribution.rs`, `crates/hares-physics/src/duct_model.rs`, `crates/hares-physics/src/ashrae152.rs`, `crates/hares-input/src/hpxml/resolve_hvac.rs`

All ducted HVAC families (`Air Conditioner`, heat-pump heater and cooler,
`Gas Furnace`, and `Electric Furnace`) share one four-tier duct distribution
precedence:

1. **Explicit DSE override:** a per-season `dse_heat` or `dse_cool` on
   `DuctConfig` delivers the clamped DSE to the served zone and discards the
   remainder outdoors with no modeled duct zone.
2. **Live dynamic duct model:** one modeled unconditioned duct zone with
   complete geometry and a known mechanical-flow direction runs the coupled
   forward and inverse duct model in [duct_model.rs](../../crates/hares-physics/src/duct_model.rs).
   It solves return-plenum and airstream conduction, supply and return
   leakage to the duct zone, outdoor makeup on a depressurized duct zone
   (zero when pressurized), general mechanical supply/exhaust imbalance, and
   PLR/RTF composition from the live zone, duct-zone, and outdoor states.
   The served zone receives the net conditioned delivery; the duct zone
   receives its pure physical gain under `ThermalCategory::DuctLoss`, and
   dynamic ducted heating declares humidity ports for both zones.
3. **Corrected static ASHRAE 152 fallback:** a single modeled duct zone uses
   `ThermalRegainPolicy::AlreadyModeled` (served share capped at `DE` from
   `DSE_no_regain`, `1 - DE` to the duct zone, and any remaining share
   outdoors), so thermal regain is credited once even for return-dominant
   ducts whose empirical DSE exceeds `DE`. An unmodeled or multi-location
   duct system uses `ThermalRegainPolicy::Credit` with `duct_zone_id: None`;
   direct callers with exterior-wall ducts and a modeled `duct_zone_id` take
   `AlreadyModeled`. The static climate-station lookup uses the
   resolved site latitude and longitude carried on `DuctConfig`'s
   `duct_latitude_deg` / `duct_longitude_deg` (legacy default coordinates
   apply only to standalone configs with no site), and a
   dynamic unit with unknown mechanical direction logs a once-per-unit warning
   and uses its corrected static fallback.
4. **Unity:** conditioned-space ducts or no ducts deliver the full capacity
   to the served zone.

`GasFurnace` passes its configured stage count plus low-stage capacity and
airflow into the shared initializer, while `ElectricFurnace` passes its
configured stage count with no low-stage capacity or airflow (the initializer
substitutes the high-speed values when selecting the multi-speed ASHRAE 152
factors). HPXML resolution parses `<DuctEffectiveRValue>` as a finite
positive IP R-value converted to SI, accumulates exact per-duct `area / R_eff`
conductance per side, and keeps explicit zero leakage distinct from absent
leakage. When ducts span more than one unconditioned zone, resolution emits a
structured warning naming the locations and falls back to static `Credit` with
no modeled duct zone rather than attributing combined losses to the first
zone. The resolved geometry and site coordinates survive autosizing through
the `duct_keys` allowlist.

Live duct sealing is available through `Dwelling::update_duct_sealing` and
`Dwelling::seal_all_ducts` in Rust and the matching Python methods. The update
validates every supplied leakage, R-value, and direct-DSE field before any
unit mutates, applies fleet changes atomically, and returns the resolved
effective DSE for one unit or the changed-unit count for a fleet.
`Dwelling::duct_distribution` reads back the resolved mode, split, leakage,
R-values, conductance, and optional dynamic-fallback served fraction. On any
unit carrying a retained duct conductance (including a latent-dynamic unit
still on the static tier), an R-value update recomputes that conductance so
the new insulation takes effect independently of whether leakage activation
arrives in the same or a later update. Ductless Room AC and mini-split units
report `None` from the equipment `duct_distribution` read-back while
retaining their internal unity distribution for physics and checkpointing;
they reject sealing updates.

The thermal solver prepares a `Copy` `DuctStepContext` (fan-off infiltration,
directional mechanical supply and exhaust flows, and the config-only
mechanical direction). On the production StarMesh path, a lightweight
state-neutral preview computes the same context before a natural-ventilation
HVAC call preview without duplicating the full prepare. When a calling step's
final committing prepare ends with the windows closed, the lightweight
preview skips the open-window airflow-network solve and the closed commit
returns before `model.solve_step`; input validation still runs in the same
typed-error order through the preview and the committing prepare; whenever
the AFN solve runs, non-convergence still fails closed with a typed error.
ScriptF and other non-StarMesh configurations keep the legacy open-preview
prepare followed by the closed committing prepare. The step pipeline pushes
each required prepared, re-prepared, or preview context to every equipment
model before ideal evaluation, including the committing context on idle
steps. A dynamic unit without a received context fails closed; a restored
unit clears its context until the next prepared or lightweight preview
context. The internal `duct_infiltration_w` telemetry channel reports the
served-zone duct-driven infiltration load, and
`duct_loss_w` reports pre-duct airstream output minus net conditioned delivery
(including duct-induced infiltration and interzone mixing) when that exchange
is a loss in the active delivery direction. It clamps a net gain to zero, so a
smaller duct-zone heat gain cannot erase a larger net loss elsewhere in the
delivery, while the physical exchange remains in the duct-zone energy balance.
`duct_infiltration_w` separately reports the
infiltration component. A restored duct snapshot must declare the same live
`sealing_supported` capability the unit derives; a mismatch fails closed
before mutation. Duct state travels inside the versioned per-equipment blobs;
the coupled Kiva soil state separately uses global checkpoint version 44 and
thermal snapshot version 11. Furnace, air-conditioner, and heat-pump-heater
checkpoints persist the live duct snapshot at per-equipment versions 6, 10,
and 11 respectively, with the air-conditioner version forwarded by heat-pump
coolers; the air-conditioner and heat-pump-heater blobs also persist the
startup timer-reset count, and earlier per-equipment blobs are refused. The physics rationale and the
intentional divergences from OCHRE and the EnergyPlus EMS `@Abs(Qducts)`
shortcut are recorded in
[PHYSICS_DECISIONS.md](../PHYSICS_DECISIONS.md) and
[alignment/DIVERGENCES.md](../alignment/DIVERGENCES.md) D-065 and D-066.

## Grid Outage Behaviour

All HVAC families force off at the control level when the home bus is
de-energized (`!env.grid.bus_energized(bus_id)`): compressors, ER backup,
blowers/circulators, crankcase heaters, and gas furnaces/boilers cannot
fire either (their blowers, pumps, and burner controls are electric).
Islanded (battery/generator-backed) homes keep an energized bus and keep
conditioning. See [outage-behavior.md](../outage-behavior.md).
