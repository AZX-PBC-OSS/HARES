# OCHRE BESTEST Case 600 comparison: the input identity ledger, the one-factor arms, and the verdict

The independent OCHRE runner (`scripts/ochre_bestest_600.py`) reports an
annual heating load of 4540.268903721844 kWh against the ASHRAE 140-2023
Annex B8 Case 600 band [3993, 4504] kWh, 36.27 kWh above the band ceiling,
and a reference cooling load of 5614.803577254101 kWh inside the
[5432, 6162] band, after enforcing the conformant `600.toml` input identity:
`mass_multiplier = 1.0`, the conformant Section 7 raised floor, the 0/0
underfloor insulation, the 25 mm timber floor (650 kg/m3, 1200 J/(kg K)),
and the non-leap 2023 year. This report records the comparison's input
identity ledger, the one-factor arms measured over the pre-conformance
construction as historical attribution, and the verdict: **the runner is not
an acceptance oracle for the Annex B8 bands**; it is a reference tool whose
model semantics still diverge from the case. The bands are untouched.

Everything here is OCHRE-side evidence. The runner imports the vendored
OCHRE (`vendors/OCHRE` at 58f39d8746520786c26c02ce4c08618d3053c422) and
never the HARES engine, so nothing below supports a claim about HARES
itself.

## The baseline and its determinism

The runner rerun twice in a fresh process each time: the annual totals
agree to 12 significant digits (heating 4540.268903721844 kWh, cooling
5614.803577254101 kWh). Individual hourly rows carry float noise at the
5e-12 relative level from the linear solves; the noise's contribution to
an annual sum is about 1e-12 kWh. The one-factor arms' deltas are many
orders of magnitude larger, so every attribution below is safe.

## The input identity ledger

Each row: the fixture's value and its source, the script's OCHRE-side
value and its source, and the disposition.

| Item | The fixture (tests/fixtures/bestest/600.toml) | The script's OCHRE construction | Disposition |
| --- | --- | --- | --- |
| Weather file | `[weather] epw_path` -> `data/examples/USA_CO_Denver.epw` | `vendors/OCHRE/ochre/defaults/Weather/USA_CO_Denver.Intl.AP.725650_TMY3.epw` | **Identical bytes** (md5 4747d7fae85d1b1dccf7f66154ad8cb4): the same Denver TMY3, 8760 rows |
| Weather timestamps | The engine reads each record by its own month/day/hour stamp, the site's standard offset, never a running index (docs/PHYSICS_DECISIONS.md, the weather section) | `set_annual_index` discards the stamps and re-indexes the 8760 rows sequentially at :30 (the EPW hour-ending convention's midpoint); `resample_and_reindex` bins them to the next hour | **Mismatch, OCHRE's own convention**: schedule step n carries EPW row n-1. Row 0 doubles at steps 0 and 1; row 8759 (Dec 31, -19.4 C) never enters. One-factor arm I: -4.13 kWh heating, -23.57 kWh cooling |
| Duration | `[simulation] duration` = 31536000 s = 365 days | `duration = dt.timedelta(hours=8760)` | **Match** (8760 hourly steps) |
| Calendar year | `[simulation] start_time` = 2023-01-01T00:00:00-07:00 (non-leap) | `SIM_YEAR = 2023` (non-leap) | **Match** (both run the 2023 typical year) |
| Thermal mass multiplier | `[geometry] mass_multiplier = 1.0` | `_build_envelope` passes `"Thermal Mass Multiplier": THERMAL_MASS_MULTIPLIER = 1.0`; OCHRE's `Envelope` defaults the multiplier to 7 when the key is omitted (`Models/Envelope.py:445`) | **Match** (the runner passes the fixture value explicitly; the preflight witness pins the fixture value and the assembled zone capacitance at the 1x air capacitance the fixture declares, not OCHRE's 7x default) |
| Warmup | The `[simulation]` comment names the default converging warm-up (the EnergyPlus criteria), prepended and replayed until the loads converge | A fixed 24 h warmup consumed from the year's head: the reported window is 8736 h (Jan 2 through Dec 31) | **Mismatch, measured**: the warmup is nearly converged by 24 h (extending it to 168 h and 336 h moves the annual load -0.22 and -0.62 kWh), but the consumed window drops Jan 1's 37.3 kWh of heating. The prepended-warmup arm (the full year reported): +35.70 kWh heating |
| Schedule indexing (gains, setpoints) | Constant 200 W gains, occupancy 0, setpoints 20/27 C, deadband 0 (the `[schedule]`, `[setpoints]`, `[simulation]` tables) | The same constants written onto every schedule row (`_build_schedule`) | **Match** |
| Internal gains representation | `internal_gains_radiant_fraction = 0.6`: 200 W, 100% sensible, 60% radiative / 40% convective (ASHRAE 140-2017 Addendum a Section 5.2.1.7; docs/PHYSICS_DECISIONS.md, "The BESTEST internal-gain radiant fraction is the standard's case input") | 200 W at the zone air node only: OCHRE hardcodes "Radiative Gain Fraction (-)": 0 (`utils/hpxml.py:1567`), folds convective and radiative into one sensible fraction (`Equipment/Equipment.py:80-87`, the FUTURE comment), and the Envelope schedule path injects "Internal Gains (W)" into `zone.internal_sens_gain` (`Models/Envelope.py:1274`) with no surface term | **Unrepresentable**: no OCHRE input carries the split. The runner reports the case at 0% radiant. Kept explicit in the comparison's metadata; it disqualifies the runner as an acceptance oracle |
| Materials | Per-boundary layers with thickness, conductivity, density, specific heat (the `[[boundaries.material_layers]]` tables; floor insulation `1.003 m`, `0.040 W/m-K`, `0/0` mass) | `_MATERIALS_CSV` carries the same layers including the floor's `0/0` insulation; the witness test checks each value and derives the R sums (1.789 / 2.994 / 25.254 m2-K/W) | **Match** (the `c_wall` runtime diagnostic checks the wall's capacitance against the fixture every run) |
| Windows | Two 6 m2 south windows, U 3.0 W/m2-K, SHGC 0.769 | `WINDOW_AREAS_M2 = [6.0, 6.0]`, `WINDOW_U_FACTOR = 3.0`, `WINDOW_SHGC = 0.769`, `Shading Fraction (-): 1.0` (no shading) | **Match** |
| Surface optics | Interior optics 0.6 absorptance / 0.9 emittance; the raised floor's exterior face has zero underside solar absorptance and 0.9 exterior emittance | Interior `SOLAR_ABSORPTANCE = 0.6`, exterior walls/roof 0.6; raised-floor floor has exterior solar absorptivity 0 and interior solar absorptivity 0.6 | **Match** |
| Films | The engine's interior/exterior film regime is its own (TARP-family, with the engine's LWR treatment) | OCHRE's TARP interior / DOE-2 exterior convection-only films; the lookup adds film R 0.9 to every boundary (the script's floor comment claimed 1.5; "Floor" is not in OCHRE's 1.5 list - corrected in this row) | **Model semantics, not an input**: documented; no OCHRE input changes it |
| Ground / raised floor | The conformant raised floor is an `Outdoor` surface with zero underside solar, zero wind, and no ground coupling (ASHRAE 140 Section 7.2.1.5) | The floor is an `Outdoor` boundary with tilt 180, exterior solar absorptivity 0, and an explicit zero-wind exterior film computed through OCHRE's own natural-convection correlation | **Match in boundary condition** (the reference model's remaining film/radiation semantics are OCHRE's) |
| Mechanical gains | None declared | None set | **Match** |

## The measured OCHRE-side quantities

From the runner's own schedule construction (the 8760-row resampled
year):

- Annual dry-bulb average: 10.8755 C (the raw EPW row order: 10.8753 C;
  the resample's row-0 duplicate and final-row drop move the mean by
  0.0002 C).
- Monthly-mean dry-bulb half-range: 11.5776 C (the monthly means run
  from -0.070 C in February to 23.086 C in June on the schedule's
  index).
- The ground series OCHRE actually drives the floor with: mean 10.8202 C,
  ranging 4.6169 C (March) to 17.0999 C (September), a monthly half-range
  of 6.2413 C.
- The engine's derivation over the same EPW: mean 10.875342 C, amplitude
  11.576200 C, phase day 35 (-0.70 C at day 35, +22.45 C at day 217).

## The arms

One factor per arm against the runner's own construction, everything
else byte-equal. The harness drives the Envelope by per-step row dicts
(the script's own loop, verbatim, with `hvac_gain` reset in the deadband
branch exactly as the script's loop has it) and switches off the
Envelope's redundant internal schedule feed; the BASE control reproduced
the pre-conformance script's runner exactly (4402.009434401147 kWh
heating), proving the harness equivalent. Each arm's delta is the named
factor's annual leverage.

| Arm | The one changed factor | Heating (kWh) | Cooling (kWh) | d heating | d cooling |
| --- | --- | ---: | ---: | ---: | ---: |
| BASE | the script's own flow (the control) | 4402.009 | 5475.976 | - | - |
| C1 | the calendar year label: 2022 | 4402.412 | 5476.946 | +0.402 | +0.970 |
| C2 | the calendar year label: 2021 | 4402.897 | 5478.147 | +0.888 | +2.171 |
| W0 | the warmup prepended at 0 h, the full 8760 h year reported | 4438.065 | 5484.037 | +36.056 | +8.061 |
| W1 | the warmup prepended at 24 h, the full year reported | 4437.710 | 5484.058 | +35.700 | +8.082 |
| W2 | the warmup prepended at 168 h | 4437.487 | 5484.043 | +35.477 | +8.067 |
| W3 | the warmup prepended at 336 h | 4437.089 | 5484.076 | +35.080 | +8.100 |
| I | the standard hour-beginning weather alignment (row n at step n) | 4397.879 | 5452.404 | -4.130 | -23.571 |
| G | the ground series: the engine's derivation | 4418.145 | 5486.225 | +16.136 | +10.249 |
| W1+I | the window and the alignment together | 4431.772 | 5460.526 | +29.763 | -15.450 |

Reading the table:

- **The calendar is exonerated.** The year label's whole leverage on the
  heating load is under 1 kWh; and the fixture's leap-2024 shape is not
  merely unmeasured but unrepresentable (the raise).
- **The warmup's state initialization is nearly converged.** W0 against
  W1 isolates the initial transient at 0.36 kWh; extending the prepended
  warmup from 24 h to 168 h and 336 h moves the annual load by -0.22 and
  -0.62 kWh. The 24 h warmup is not the problem.
- **The window is real but the wrong way.** Reporting the full weather
  year (the case's own duration semantics: the warmup is initialization,
  not part of the year) ADDS 35.7 kWh of heating: Jan 1 is a cold day,
  and the consumed-warmup treatment was dropping it from the total. The
  full-year heating stays inside the band at 4437.7 kWh.
- **The weather alignment's heating leverage is modest.** The one-hour
  lag, the doubled row 0, and the dropped final row are worth -4.13 kWh
  of heating; the cooling response (-23.57 kWh) is larger because the
  lag misaligns the EPW radiation against the sun position, which
  matters for gains, not for envelope losses.
- **The ground derivation's leverage is modest and also the wrong way.**
  Feeding the engine's ground series (a more volatile series than
  OCHRE's damped GTEMP) raises the heating load 16.14 kWh.

## The verdict

With the conformant `600.toml` input identity (`mass_multiplier = 1.0`, the
Section 7 raised floor and separate floor optics, the 0/0 underfloor
insulation, the corrected 25 mm timber floor, and the non-leap 2023 year)
the OCHRE reference runner's annual heating is 4540.27 kWh (above the
[3993, 4504] ceiling by 36.27 kWh) and its annual cooling is 5614.80 kWh
(inside [5432, 6162]). OCHRE's own model semantics still keep it a
reference tool rather than an acceptance oracle: air-node-only internal
gains at 0% radiant (the case's 60% radiant / 40% convective split is
unrepresentable), convection-only films, its solar transposition, its
one-hour weather alignment, and its fixed 24 h warmup. Those known
simplifications shift OCHRE's annual loads relative to the standard; they
are OCHRE limitations, not evidence against HARES. The case's prescribed
input identity is the authority, HARES implements that declared physics
directly, and HARES's conformant result is therefore the authoritative one
rather than a value adjusted to match OCHRE. Both measured reference loads
are recorded and pinned in `tests/python/test_ochre_bestest_600.py` with
their documented band comparison status; no HARES-side conclusion is drawn
from this OCHRE-only evidence, and both ASHRAE bands are untouched.

The one-factor arm table above was measured on the pre-conformance 2024
leap-start, ground-floor construction and remains as historical attribution
of the comparator's own model differences (calendar, warmup, weather
alignment, internal gains); it is not a measurement of the conformant
raised-floor construction.

## The preflight witnesses

`tests/python/test_ochre_bestest_600.py` now pins, without annual runs:

- the bands' byte identity with the published Annex B8 values;
- the script's input identity against `600.toml` item by item (gains,
  setpoints, deadband, infiltration, timestep, duration, volume, mass
  multiplier and assembled zone capacitance, optics, areas, orientations,
  windows, and every material layer with the derived R sums);
- the weather file's byte identity between the runner and the fixture;
- OCHRE's leap-year raise (the conformant fixture now starts in 2023, so
  this is a reference-tool constraint rather than a fixture mismatch);
- the schedule's one-hour alignment lag (row 0 doubled, the final EPW
  row dropped);
- the internal gains' air-node injection with no radiant surface term,
  with the vendored hardcode and fold drift-locked;
- the comparison's limitation metadata: the declared mismatch set and
  the acceptance-oracle disposition.

The existing slow tests continue to repeat the output-schema,
thermostat, and integration-length checks: both reference loads are held to
their measured records, the heating load is asserted above the unchanged
band ceiling, the cooling load is asserted inside its unchanged band, and
the comparison limitation metadata records the OCHRE-side attribution.

## Reproducing the arms

The arms run through the script's own construction
(`_build_schedule_for_year`, `_build_envelope`, and the script's
`_run_simulation` stepping loop). An arm builds the year schedule with
its one factor changed (the year label; the weather stamps shifted back
30 minutes without the resample; the ground column replaced; the warmup
rows prepended before Jan 1), constructs the Envelope, switches off the
redundant internal schedule feed (`envelope._has_schedule = False` - the
row dicts already override every registered schedule key each step, and
the BASE control proves equivalence), and steps the script's loop over
the arm's rows, dropping the warmup prefix from the records. Arms are
about 9 s each through the heavy lane.
