# OCHRE ballpark fixture corpus

These fixtures hold OCHRE-generated reference outputs used as a **ballpark
comparison point** for HARES, not as a correctness oracle. HARES targets
better-than-OCHRE physics per ASHRAE Handbook of Fundamentals and the
EnergyPlus Engineering Reference; deviations from OCHRE are investigated
but not necessarily corrected.

For published-tool-validated correctness testing, see:

- `tests/bestest/`: ANSI/ASHRAE 140-2023 Cases 600, 600FF, 640, 900,
  900FF against the Annex B8 published bands (Tables B8-1, B8-2 and
  B8-5).
- `tests/fixtures/parity/ashrae_rc_reference.json`: independently derived RC
  reference (ASHRAE HoF + EnergyPlus Eng. Ref.) for static envelope checks.

## License

The OCHRE-generated reference outputs are covered by OCHRE's BSD-3-Clause
notice. The shared `data/examples/USA_CO_Denver.epw` weather source is NREL
TMY3 data with NREL NSRDB attribution and CC BY terms, and the Denver copy
is also covered by OCHRE's BSD-3-Clause notice. The
`resstock_bldg0112631_24h` building and schedule are ResStock-derived and
carry the [ResStock CC-BY-4.0 attribution](../resstock/README.md).
Repository-wide third-party notices and license texts are collected in
[THIRD_PARTY_NOTICES.md](../../../THIRD_PARTY_NOTICES.md).

## Fixture layout

Each fixture directory is identified by climate/equipment mix and holds:

- `building.xml`
- `schedule.csv`
- `reference_output.parquet`: OCHRE output (ballpark reference only)
- `config.toml`

Every fixture shares the canonical hourly weather file
`data/examples/USA_CO_Denver.epw`. A fixture may carry its own `weather.epw`
to override the shared source for that case.

The test harness generates the zero-order-held weather on demand from the
fixture's hourly weather source (the shared canonical file unless the fixture
carries its own override) at the fixture's step (`[simulation] time_res`),
through the shared Rust helper matching the Python adapter's `hold_weather`
bytes and OCHRE's 30-minute phase. No held EPW is committed: HARES reads the
generated held file to match the stepped weather in OCHRE's reference.

The 13 complete fixtures are:

- `cz2a_gas_furnace_ac_res_wh`
- `cz2a_pv_ev`
- `cz4a_ashp_hpwh`
- `cz4a_ashp_hpwh_active`
- `cz4a_battery_only`
- `cz4a_pv_battery`
- `cz4a_pv_only`
- `cz5a_ev_charging`
- `cz5a_ev_only`
- `cz5a_minisplit_gas_wh`
- `cz6b_pv_battery_ev`
- `cz6b_resistance_res_wh`
- `resstock_bldg0112631_24h`

## Metric contract

The harness derives each fixture's required metric set from a single
`Dwelling::from_config` preparation: the equipment roster, the report
verbosity, and whether the building declares an attic zone. No fixture
config lists its metrics, so a metric cannot be dropped from a run by a
stale hand-maintained list, and every derived metric must produce a check or
fail closed naming the fixture, metric, side, and expected column. The
assembled corpus executes 70 checks across the 13 fixtures with zero skips.

The per-metric checks are:

- `zone_temperature_conditioned_mae_c`: the indoor temperature, exact
  `"Temperature - Indoor (C)"` on both sides.
- `zone_temperature_unconditioned_mae_c`: at verbosity 5 and above, an
  unconditioned zone temperature paired by exact column name, so an Attic is
  never compared against a Foundation.
- `short_window_hvac_energy_relative_percent`: HVAC energy per fuel, once,
  from the end-use totals where a frame carries them and the unit columns
  otherwise.
- `annual_water_heater_energy_relative_percent`: see "Water-heating
  resolution" below.
- `short_window_total_site_energy_relative_percent`: the whole-site electric
  total.
- `peak_hvac_power_relative_percent`: the maximum HVAC electric power.
- `ev_soc_mae_absolute`: the EV state of charge on the four EV fixtures.

## Reference generation

`tests/python/generate_parity_reference.py` regenerates every
`reference_output.parquet` from the fixture's `building.xml`, `schedule.csv`,
its weather source (the canonical `data/examples/USA_CO_Denver.epw` unless the
fixture carries its own `weather.epw` override), and `config.toml`. OCHRE's
single- and two-speed HVAC defaults to discrete bang-bang thermostat
cycling below a 5-minute timestep (`use_ideal_capacity = False`), whereas
HARES's unified sub-300 s controller holds the load-to-setpoint path through
the thermostat deadband. The generator therefore sets OCHRE's
`use_ideal_capacity = True` for `HVAC Heating` and `HVAC Cooling` only
(`OCHRE_HVAC_EQUIPMENT_OVERRIDES`), putting both comparators on the same
control-law premise. Water heaters keep OCHRE's default path because HARES's
water-heater behavior is unchanged. Regeneration pins numpy's seed and
`PYTHONHASHSEED=0`, writes sorted columns, and re-running over the corpus
produces byte-identical parquet files.

## Water-heating resolution

HARES reads its water-heating electric end-use aggregate
(`"Water Heating End Use Electric Power (kW)"`) and never the unit-level
columns the aggregate already sums, so a unit column cannot double-count.
Combustion water heating sums each roster instance's own gas column once,
converted with kWh per therm. OCHRE reads its single
`"Water Heating Electric Power (kW)"` and `"Water Heating Gas Power
(therms/hour)"` columns. A missing or wrong-length column fails closed with
its fixture, metric, side, and expected column; a null or non-finite cell
also names its row.

## EV state-of-charge resolution

The four EV fixtures pair HARES' exact `"Electric Vehicle SOC (-)"` against
OCHRE's exact `"EV SOC (-)"`, checked with the `0.01` absolute-MAE band.

## The active-compressor HPWH fixture

`cz4a_ashp_hpwh` runs one hour on Jan 1 with a default hot tank and zero
draws, holding the HPWH in standby. `cz4a_ashp_hpwh_active` is its sibling:
the same building, schedule, and weather, at `verbosity = 7`, with
`[overrides]."Heat Pump Water Heater".initial_tank_temp_c = 40.0`. That one
`[overrides]` entry is the single source of truth for the cold start, and
`tests/python/generate_parity_reference.py` passes the same value to OCHRE's
native `Water Tank = {"Initial Temperature (C)": val}` kwarg.

The fixture declares a `[water_heater]` active-compressor precondition the
harness enforces on both sides before accepting its water-heating
comparison: the roster declares exactly one Heat Pump Water Heater; HARES
runs at least 30 steps in `OperatingMode::HeatPumpWH` with no
`BackupElement` or `HeatingHPAndER` takeover; OCHRE carries a finite
`[0, 1]` heat-pump on-fraction with at least 30 positive steps and never
delivers more heat than the running compressor's capacity. The fixture
prints its observed counts on the `hpwh_active_steps` line.

With the reference generated on OCHRE's ideal load-to-setpoint HVAC path (see
"Reference generation"), its water-heating residual passes under the global
`0.5 %` water-heater band with no per-fixture override: HARES and OCHRE agree
to about 0.0007% over the cold-start hour. HARES evaluates the compressor's
wet-bulb input at the zone wet bulb, which the CZ4A Jan 1 midnight window
puts at 3.84-4.45 C (mean 4.06 C); the HPWH curve domain is
`DEFAULT_INLET_WET_BULB_BOUNDS_C = (0.0, 100.0)` C in
`crates/hares-equipment/src/water_heater/hpwh_compressor.rs`, matching
OpenStudio-HPXML and EnergyPlus, so OCHRE's unclamped evaluation is
reproduced instead of clamping the wet bulb up to 5.0 C.

## Recorded divergence

`resstock_bldg0112631_24h` locks its water-heating comparison with a
two-sided `RecordedDivergence` band rather than ordinary parity. OCHRE's
reference drops the fixture's `Water Fixtures (L/min)` draw (see
`docs/alignment/DIVERGENCES.md` D-017), so HARES' gas draw sits far above the
reference by design. The lock holds each side within `2.0 %` of its recorded
value independently, so a drift of either side fails even as the raw
divergence moves. The recorded anchors live in the `fixture_rule` table in
`tests/parity/metrics.rs`.

The same fixture locks its HVAC energy and peak power the same way. Its
HPXML declares an inverted 72 F / 68 F pair: OCHRE separates the pair by its
fixed `1.0 C` minimum (`20.611 / 21.611 C`) while OpenStudio-HPXML and HARES
reconcile it to the exact midpoint (`21.111 / 21.111 C`), and OCHRE credits
duct thermal regain twice while HARES's dynamic duct model moves the physical
heat through the crawlspace duct zone (see `docs/alignment/DIVERGENCES.md`
D-052, D-064, and D-065), so the reference's HVAC energy and peak power sit below
HARES' over the window. The two-sided locks hold each side within `2.0 %` of
its recorded value independently, keeping the divergence visible rather than
hiding it behind a loose band. The conditioned-zone MAE stays under its
`0.63 C` fixture rule, and the fixture runs with no step-0 cooling and no
simultaneous heating and cooling.

## Unsupported surfaces

- Stationary battery state of charge: OCHRE v0.9.2 does not parse HPXML
  `<Battery>`, so there is no comparable reference series.
- String equipment-mode cycles: OCHRE omits mode strings below verbosity 7
  and the generator's parquet writer drops non-numeric columns, so no cycle
  count is comparable.

## Starting temperature

Each window starts cold. OCHRE draws its starting indoor temperature at
random within half the deadband, unseeded, while HARES draws its own,
seeded; a 1-hour window then measures the two draws. A fixture's
`[ochre] initial_temp_setpoint_c` is the temperature HARES starts from,
and `tests/python/generate_parity_reference.py` pins OCHRE to it. The
harness fails when HARES no longer starts there or the reference does
not, so a changed draw forces a re-pin and a regenerated reference. The
generator seeds numpy with the fixture's `master_seed` and pins
`PYTHONHASHSEED=0` before importing OCHRE so dict and set iteration order
stays deterministic during generation, making a regenerated reference
byte-reproducible.

## Tolerance bands

The driver at `tests/parity/mod.rs` enforces tolerances configured in
`tests/parity/tolerance.rs`. These bands are sized relative to ASHRAE 140
published residuals (+/- 1 C annual-mean zone temperature), not OCHRE-exact
parity. Short-window (1 h or less) bands are intentionally looser than the
24-72 h conditioned-oracle suite to accommodate single-cycle phase offsets
between HARES and OCHRE.
