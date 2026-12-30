# Weather Pipeline

How HARES ingests weather data, computes derived quantities, and delivers
per-timestep environmental state to equipment and solvers.

---

## Module Layout

```
hares-input/src/
|-- cache.rs            Single-flight caches shared by weather, forcing, and parsed-input layers
|-- epw.rs              EPW file parser, sky temp, ground temp models
|-- forcing.rs          Surface-independent forcing table and lazy block builder
|-- psm3.rs             NREL PSM3/NSRDB CSV parser (5/15/30/60-min native solar)
|-- tmy3.rs             NREL TMY3 CSV parser
|-- external_weather.rs WeatherTick, annual climate summary, external config
|-- weather.rs          WeatherTimeSeries, WeatherFormat dispatch, resampling

hares-core/src/
└── environment.rs      EnvironmentManager: offset alignment, per-timestep state, DST

hares-physics/src/
├── solar.rs            Solar position (Spencer 1971), Perez tilted irradiance
├── psychrometrics.rs   Humidity ratio, wet-bulb, enthalpy, saturation pressure
└── water_mains.rs      Burch-Christensen mains water temperature model

hares-types/src/
└── environment.rs      WeatherState, SurfaceIrradiance, ZoneState
```

---

## File Format Support

HARES supports multiple weather file formats via a unified dispatch layer.

### Inputs and Unified Dispatch

**Entry points**: `WeatherInput` names where a run's weather comes from,
and `hares-input::ParsedWeather::parse(&WeatherInput)` (with the lower-level
`parse_weather(path)` for file documents) dispatches it to the matching parser:

- `WeatherInput::Path(PathBuf)` reads a weather document and detects its
  format.
- `WeatherInput::Text { content, format }` and
  `WeatherInput::Bytes { content, format }` parse an in-memory document with
  the caller's explicit format.
- `WeatherInput::External(ExternalWeatherConfig)` is the file-free external
  form: there is no weather document to detect, and its values are supplied
  per step as `WeatherTick` values.

For a path, detection (`detect_weather_format`) is:
- `.epw` extension -> EPW parser
- `.csv` extension -> header sniffing:
  - Line 1 starts with `Source` and has 10 or more fields, and line 3 carries
    `Year`, `Month`, `Day`, `Hour`, `Minute` and at least one of `GHI`/`DNI`/`DHI`
    -> **PSM3**
  - Line 1 contains ResStock's `Dry Bulb Temperature` and
    `Global Horizontal Radiation` columns -> **ResStock CSV**
  - Line 2 carries TMY3's `Date (MM/DD/YYYY)`, `Time (HH:MM)` and solar columns
    -> **TMY3**
- Other extensions -> descriptive error naming the supported formats.

```rust
pub enum WeatherFormat {
    Epw,          // EnergyPlus Weather
    Psm3,         // NREL NSRDB PSM3 (SAM format)
    ResStockCsv,  // ResStock simplified CSV (AMY 2018, etc.)
    Tmy3,         // NREL TMY3 CSV
    External,     // File-free external weather (no document parser)
}
```

Dwelling construction consumes the `WeatherInput` on its config (or a
`ParsedWeather` handle), so a run can use a detected file, an in-memory
document, or an external configuration without a file.

---

## EPW Parsing

**Entry point**: `hares-input::epw::parse()`

### Fields Extracted

| EPW Field               | Stored As             | Units   | Validation Range |
|-------------------------|-----------------------|---------|------------------|
| Dry-bulb temperature    | `dry_bulb_c`          | °C      | [−60, 55]        |
| Dew-point temperature   | `dew_point_c`         | °C      | ≤ dry-bulb       |
| Relative humidity       | `rel_humidity_pct`    | %       | [0, 100]         |
| Barometric pressure     | `pressure_kpa`        | kPa     | [60, 110]        |
| GHI                     | `ghi_w_m2`            | W/m²    | [0, 1500]        |
| DNI                     | `dni_w_m2`            | W/m²    | ≥ 0              |
| DHI                     | `dhi_w_m2`            | W/m²    | ≥ 0              |
| Wind speed              | `wind_speed_m_s`      | m/s     | [0, 60]          |
| Wind direction          | `wind_dir_deg`        | °       | [0, 360)         |
| Opaque sky cover        | `opaque_sky_cover`    | 0-10    | [0, 10]          |
| Horizontal infrared     | `horizontal_infrared_w_m2` | W/m² | [0, 700]    |
| Liquid precipitation    | `liquid_precip_m`     | m       | ≥ 0              |

EPW pressure field is in Pa; converted to kPa at parse time. Precipitation is
mm → m. Record count must be exactly 8760 (standard year) or 8784 (leap year).

### Computed at Parse Time

**Sky temperature**: derived from horizontal infrared radiation:
- Primary: Stefan-Boltzmann inversion: `T_sky_K = (IR / σ)^0.25`
- Fallback (IR < 50 W/m²): Clark-Allen empirical model:
  `T_sky_K = T_db_K × [0.787 + 0.764 × ln(T_dp_K / 273.15)]^0.25`

**Ground temperature**: hybrid approach:
- Preferred: Monthly values from EPW header (GROUND TEMPERATURES), interpolated
  to each hour
- Fallback: DOE-2 sinusoidal damped model from monthly dry-bulb averages:
  `T_ground(day) = T_avg − ΔT × gm × cos(2π·day/365 − 0.6 − atan(z))`
- Default: 10.0°C constant if all else fails

---

## PSM3 Parsing

**Entry point**: `hares-input::psm3::parse_psm3()`

Parses NREL's Physical Solar Model v3 (PSM3/NSRDB) CSV format, which provides
native sub-hourly solar data at 5, 15, 30, or 60-minute intervals, eliminating
interpolation artifacts for solar fields.

### Key Differences from EPW

| Aspect               | EPW                    | PSM3                           |
|----------------------|------------------------|--------------------------------|
| Native resolution    | Hourly (3600 s)        | 5/15/30/60 min (auto-detected) |
| Solar data           | Period-average          | Period-average at native res   |
| Infrared radiation   | Measured (field 12)     | Not available                  |
| Sky temperature      | Stefan-Boltzmann from IR| Clark-Allen empirical model    |
| Ground temperature   | EPW header or DOE-2     | DOE-2 from monthly dry-bulb   |
| Pressure units       | Pa → kPa               | mbar → kPa (÷10)              |
| Surface albedo       | Not in EPW              | Available per-timestep         |

Record counts validated for the detected interval (e.g., 105120 records for
5-minute data in a standard year).

### Shared Helpers

Sky temperature and ground temperature models are `pub(crate)` functions in
`epw.rs`, shared by both parsers:
- `clark_allen_sky_temp_c()`: empirical sky temp from dry-bulb and dew-point
- `doe2_ground_temp_monthly()`: DOE-2 sinusoidal model from hourly dry-bulb
- `doe2_ground_temp_from_monthly_avg()`: DOE-2 from pre-computed monthly means
  (used by PSM3 via `compute_monthly_means_sub_hourly()`)

### WeatherMeta

Both parsers produce `WeatherMeta` with a `source_step_secs` field indicating
the native timestep (3600 for EPW, 300/900/1800/3600 for PSM3). This controls
resampling behavior: native-resolution data is not resampled unnecessarily.

---

## Storage Format

`WeatherTimeSeries` stores data column-major: one `Vec<f64>` per field.
Access is O(1) by field and timestep index:

```rust
let temp = series.get(WeatherField::DryBulbC, timestep_idx);
```

After EPW parse, fields are hourly (8760/8784 entries). PSM3 data retains its
native resolution. Both use the same column-major structure. At construction
the environment resolves the source into a `ResampledWeather` grid: same-step
reads and downsampled runs materialize their rows, while hourly files at
sub-hour steps use the lazy hourly layout, which computes the canonical
interpolated row on demand and caches up to four 900-row blocks shared across
dwellings. The explicit eager `ParsedWeather::resampled` and
`ResampledWeather::materialize` paths fail closed when their estimated
materialized payload exceeds 64 MiB; `resample_weather` applies the same
64 MiB bound to its output batch before allocating.

---

## Sub-Hourly Resampling

`WeatherTimeSeries::resample(target_step_secs, first_hour, start, weather_year)`
converts source data to the simulation timestep. No-op when source and
target resolution match. `ResampledWeather` applies the same canonical rules
without materializing every sub-hour row up front, using lazy hourly blocks
bounded at four 900-row slots per grid; the explicit eager path enforces the
64 MiB payload limit. The rules follow EnergyPlus's own weather handling
(`WeatherManager.cc`), not a curve fit:

| Case                                   | Algorithm                                                                                                                               |
|----------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------|
| Sub-hourly file at any other step      | Error, naming both intervals - EnergyPlus refuses the run the same way ("Number of intervals per hour on Weather file does not match specified number of Time Steps Per Hour", `WeatherManager.cc:715-722`) |
| Hourly file at a step longer than an hour | The interval mean of the records the step covers (EnergyPlus has no timestep longer than an hour, so this is a HARES convention)       |
| Hourly file at a step shorter than an hour | EnergyPlus's interpolation (`WeatherManager.cc:3043-3128`), per field type in the table below                                          |

| Field (hourly file, sub-hourly step)     | Algorithm                                                              |
|------------------------------------------|------------------------------------------------------------------------|
| Point fields (dry-bulb, dew-point, pressure, infrared, humidity ratio) | Linear last-hour interpolation evaluated at the step's end |
| Wind direction                           | Interpolates on the circle                                             |
| Precipitation                            | The weighted depth divided by the steps per hour (total preserved)     |
| Solar flux (GHI, DNI, DHI)               | The hour's midpoint interpolation (the hourly average is the hour's midpoint value) |
| Sky temperature                          | Recomputed from the step's interpolated inputs, never interpolated itself |
| Ground temperature, surface albedo       | Hold the hour's record                                                 |

The first hour of the run interpolates from hour 24 of the run's first day
(`FirstHour::Hour24`, the default) or hour 1 (`FirstHour::Hour1`), never
from a record before the run's first day.

---

## Timestep Alignment

### Calendar-Date Weather Addressing

Weather records are addressed by the step's local standard-time calendar date
and time slot (`WeatherAddressing::record_at`), not by a running index and
with no fixed midpoint subtraction in addressing. The site's standard UTC
offset fixes local standard time; a civil daylight-saving display offset never
shifts weather lookup. Solar midpoint interpolation of hourly irradiance is a
resampling rule (see Sub-Hourly Resampling), not an addressing shift.

The addressing rule is chosen by `WeatherYear`:

- **Typical** (the default): the step's month, day, and time slot address the
  file's records whatever the stamps' years. A 366-day file is indexed by the
  leap calendar's day ordinal; a 365-day file uses the shared 365-day ordinal,
  so dates after February 29 map one slot back and a missing February 29 is not
  read. Day indexes wrap at the file's January 1 when a run crosses the year
  end, and the time slot is the step's seconds into the day divided by the
  file's record interval, wrapping at the file's record count.
- **Actual**: the run must lie inside the file's own dated records. The step's
  date and time slot are looked up in the file's dated index; a step outside
  the first record's interval start through the last record's interval end
  fails closed. A run that includes a February 29 the file has no records for
  is fatal.

There is no `(current_step + offset) % weather.len()` rolling index and no
1800-second EPW midpoint offset in addressing. Weather indexing stays on the
fixed standard offset, independent of DST.

Synthetic annual schedules address by calendar date and time as well;
explicitly timestamped schedules use elapsed seconds from their first
timestamp (see [Schedule Sources](schedule-sources.md#timestamp-addressing)).

---

## Per-Timestep State Construction

`EnvironmentManager::update()` produces a fresh `WeatherState` each timestep
in five sequential steps.

### Step 1: Weather Lookup + Psychrometrics

Read the step's canonical row from `ResampledWeather` (materialized or lazy
hourly blocks). Surface-independent forcing (humidity ratio, wet bulb,
enthalpy, day of year, solar position, mains temperature) comes from an eager
table when its estimated size is within 32 MiB, otherwise from bounded lazy
forcing blocks of 900 rows; both are shared per weather handle and time grid,
and `resample_weather` evaluates through the same path. Derived quantities are
computed from dry-bulb, dew-point, and pressure:

**Humidity ratio** (from dew-point):
```
w = (M_v / M_a) × p_ws(T_dp) / (P − p_ws(T_dp))
```
where `p_ws` is ASHRAE saturation pressure (piecewise polynomial, split at 0.01°C).

**Wet-bulb** (safeguarded Newton solve): inverts
`humidity_ratio_from_twb(T_db, T_wb, P)` on the branch-explicit psychrometer
equation to 1e-10 C, with no nested dew-point solve.

**Enthalpy** (moist air):
```
h = (c_pa × T_db + w × (L_v + c_pv × T_db)) × 1000  [J/kg dry air]
```
Constants: c_pa = 1.006 kJ/(kg·K), c_pv = 1.86 kJ/(kg·K), L_v = 2501.0 kJ/kg.

### Step 2: Per-Surface Solar Irradiance

**Solar position** (Spencer 1971, Fourier declination/EOT):

1. Day-of-year fraction: `γ = 2π(day − 1 + (minutes_utc − 720)/1440) / 365`
2. Declination (3-harmonic Fourier):
   `δ = 0.006918 − 0.399912·cos(γ) + 0.070257·sin(γ) − ...` [rad]
3. Equation of time:
   `EoT = 229.18 × (0.0000075 + 0.001868·cos(γ) − 0.032077·sin(γ) + ...)` [min]
4. True solar time: `TST = UTC_min + EoT + 4·longitude_deg`
5. Hour angle: `h = TST × 0.25 − 180` [°, clamped to [−180, 180)]
6. Altitude: `sin(alt) = sin(lat)·sin(δ) + cos(lat)·cos(δ)·cos(h)`
7. Azimuth: north-referenced via `atan2(sin(h), cos(h)·sin(lat) − tan(δ)·cos(lat)) + π`

Accuracy: ±0.01° for altitude. Suitable for building simulation timesteps.

**Perez tilted irradiance** (Perez et al. 1990) for each building surface:

Three components:
- **Beam**: `dni × cos(AOI)` (zero-clipped when AOI > 90°)
- **Diffuse** (anisotropic 3-term decomposition):
  - Isotropic: `(1 − f₁) × (1 + cos(tilt))/2 × dhi`
  - Circumsolar: `f₁ × cos(AOI) / cos(zenith)`
  - Horizon brightening: `f₂ × sin(tilt) × dhi`
- **Ground-reflected**: `ghi × albedo × (1 − cos(tilt))/2` (isotropic, albedo = 0.2)

Sky coefficients f₁, f₂ selected from 8 clearness bins:
- Clearness: `ε = ((dhi + dni)/dhi + 1.041·θ_z³) / (1 + 1.041·θ_z³)` (θ_z in radians)
- Brightness: `Δ = dhi × airmass / I₀`

**Fallback to isotropic** (Liu & Jordan 1963) when:
- Zenith > 87° (Perez singular near horizon)
- DHI < 1.0 W/m² (insufficient diffuse signal)

Output: `Vec<SurfaceIrradiance>` with `direct_w_m2`, `diffuse_w_m2`,
`reflected_w_m2`, `angle_of_incidence_rad` per surface.

### Step 3: Schedule Values

The row the schedule columns read is `EnvironmentManager::compute_schedule_idx`
(`crates/hares-core/src/environment.rs`), which dispatches on the table's
timestamp origin (`ScheduleTimestampOrigin`). Every origin addresses the table
cyclically: the address wraps modulo the table's span (rows times step). All
columns extracted for the current row. The two explicit origins address the
clock's mapped timestamps, so under a typical-year file that skips Feb 29 no
step lands on Feb 29 and an explicit table's Feb 29 rows are unread.

- **`SyntheticAnnual`** (index-only CSV or generated default): 365-day calendar
  addressing from the step's date and time, with February 29 sharing March 1's
  address and the cycle wrapping at the year end. Generated schedules store
  compact hourly source rows for valid sub-hour intervals;
  `schedule_upsample_factor` holds each source row across its run steps before
  the column read, preserving the same per-step values.
- **`ExplicitOffsetAware`**: elapsed UTC seconds from the table's first
  timestamp, divided by the sim step to the row.
- **`ExplicitLocalNaive`**: elapsed local standard-time seconds from the
  table's first timestamp, divided the same way.

**DST-aware indexing** (always available): the run resolves a daylight-
saving rule by precedence. An explicit `civil_timezone` supplies that
zone's IANA rule; `daylight_saving = "off"` forces standard time;
otherwise a home declaring `<DSTObserved>true</DSTObserved>` supplies a
fixed-date window from its HPXML extension dates, else the weather
file's numeric window, else the US default (`3/12` to `11/5`), and any
other home runs on standard time. When a rule is active, the
`SyntheticAnnual` origin converts simulation time to civil time before
computing the calendar address. This correctly handles:
- Spring forward: civil time jumps, schedule address skips one hour
- Fall back: civil time repeats, schedule address reuses one hour

The two explicit origins are never DST-converted: they address by elapsed
seconds from their own first timestamp, so the file's timestamps already fix
the mapping. Weather indexing is also never affected by DST: it stays on the
fixed UTC offset, which is physically correct for outdoor conditions. Only
synthetic annual schedules follow civil time.

### Step 4: Zone State Feedback

Zone temperatures and humidity ratios from the previous timestep's solver
output are fed back into `EnvironmentState.zones`.

### Step 5: Grid Defaults

Voltage (per-unit) and frequency (Hz) with optional override.

---

## Mains Water Temperature

**Model**: Burch-Christensen (2007), calibrated for continental US. Used by
EnergyPlus and OCHRE.

**Inputs**: Annual average outdoor dry-bulb, peak-to-peak monthly range (full
swing), day of year, hemisphere.

```
T_mains_F = T_avg_F + 6 + ratio × (ΔT_F / 2) × sin(angle)

ratio = clamp(0.4 + 0.01 × (T_avg_F − 44), 0, 1)
lag = 35 − 1.0 × (T_avg_F − 44)                      [days]
angle = 0.986 × (day − 15 − lag) + sign × 90°         [degrees]
```

`sign = −1` for Northern hemisphere (summer peak), `+1` for Southern.
The +6°F offset accounts for ground buffering above outdoor average.

---

## External Weather Ticks and Checkpoints

`WeatherInput::External(ExternalWeatherConfig)` builds a dwelling without a
weather file. The configuration carries an explicit `SiteLocation` (latitude,
longitude, elevation, and standard-time UTC offset), an
`AnnualClimateSummary`, and an optional assembly-only `initial_weather`
`WeatherTick`.

The `AnnualClimateSummary` supplies the climate constants that a file's annual
series otherwise derives: the annual mean dry-bulb temperature, the half-swing
monthly-mean amplitude, a required annual mean wind speed (there is no
invented default), the conditional ASHRAE 62.2 weather and shielding factor
required when the building's ventilation needs it, an optional ground phase
day, and an optional sky temperature model. `initial_weather` seeds the zones
and the assembly environment state, is validated against the run's start
epoch, and is never reused as step 0's runtime tick; when omitted, the
documented baseline is the annual mean temperature, 50 percent relative
humidity, annual mean wind, zero solar irradiance, and the site's ISA
pressure. External weather supports `warmup = "disabled"` only, and
`Dwelling.simulate`/`Dwelling::simulate`, `SimulationEngine::run`/`run_dwelling`,
caller-driven warm-up, `Fleet.simulate`/`Fleet::simulate`, `resample_weather`,
and non-disabled warm-up refuse an external weather input fail-closed before
mutation; tick-stepped runs finalize with `finish()`.

### `WeatherTick`

One canonical tick has seven required observations (`timestamp_unix_s`,
`outdoor_drybulb_c`, `outdoor_rh_frac`, `ghi_w_m2`, `dni_w_m2`, `dhi_w_m2`,
and `wind_speed_m_s`) and four optional authoritative fields
(`pressure_kpa`, `dew_point_c`, `sky_temp_c`, and `opaque_sky_cover` in
tenths, `0..=10`; omitted means clear sky (`0`)). Validation reuses the
weather parsers' physical bounds and fails closed on a
non-finite or out-of-range value, and on a `dew_point_c` above dry bulb by
more than the 1e-9 C rounding allowance that preserves accepted ResStock rows.
The tolerance does not snap or round the supplied value.

When `dew_point_c` is supplied it is the single authoritative moisture input:
the humidity ratio derives from it through `humidity_ratio_from_tdp`, and it
is preserved verbatim. `outdoor_rh_frac` remains required and is reported as
observed, but it is never reconciled against the supplied dew point. When
`dew_point_c` is omitted, humidity ratio and dew point derive from
`outdoor_rh_frac` through the exact ASHRAE HOF 2021 saturation curve and its
ice branch. Omitted `pressure_kpa` derives from the site's ISA pressure,
omitted `sky_temp_c` derives through the configured sky model and opaque sky
cover, and POA irradiance projects through the allocation-free Perez step
sky. When `sky_temp_c` is derived, the dew-point clear-sky models
(Clark-Allen and Berdahl-Martin) read the supplied `dew_point_c` (or the dew
point derived from `outdoor_rh_frac`), while the relative-humidity models
(Brunt and Idso) read the observed `outdoor_rh_frac`.

A tick's `timestamp_unix_s` is compared with zero skew against the dwelling's
exact current UTC epoch (`Dwelling::current_timestamp_unix_s`, independent of
any civil DST display offset). A tick is consumed by the one step it is passed
to: there is no sticky or pending setter. An external-weather dwelling
requires a fresh valid tick matching the current epoch on every step. On a
file-backed dwelling a supplied tick overrides exactly one step, the next
step reads the file again, and every applied tick records
`ReplayBlocker::ExternalInput`. A run that used any tick is not replayable
from an export, including a file-backed override and even with a recorded
script, because the manifest carries no tick history. Missing, physically
invalid, stale, or future ticks fail closed before any state mutation without
latching `terminal_error`, so a later valid tick is accepted.

Exact file-row parity requires the row's dew point plus the effective pressure
and sky temperature where applicable: build the tick with the row's
`dew_point_c` (authoritative, with no RH reconciliation), its effective
`pressure_kpa`, its `sky_temp_c` (or the sky model and opaque sky cover that
derive it), and the tick-driven irradiance and wind observations. Non-tick
channels remain external defaults or climate models: ground temperature, water
mains temperature, infiltration climate, and the configured sky model come
from `AnnualClimateSummary`, not from a weather file.

### `WeatherBatch` and fleet preflight

A `WeatherBatch` carries one scalar UTC epoch shared by every premise plus
1-D `float64` `F64Buffer` channels in `WeatherTick` field order (six required
and four optional defaulting to omitted/derived). Every channel must be a
native aligned C-contiguous `float64` buffer of the same shape `[N]`; supplied
channels must not overlap each other or, in `step_into_buffers`, any output,
voltage, or action buffer. Physical bounds are validated at construction and
again when a step copies the current channel values into a reusable Rust
`Vec<WeatherTick>` scratch buffer with the GIL held; no raw buffer pointer is
dereferenced after the GIL is released. Each `WeatherBatch` is bound to its
one scalar UTC epoch: build a fresh batch carrying the next step's epoch for
each successive step (the same backing arrays may be reused or mutated to
fill it), while reusing the same batch object with mutated arrays is valid
only for a same-epoch retry or restore. The scratch capacity survives across
steps.

`SteppableFleet` supplies a one-shot weather argument as a broadcast
`WeatherTick`, per-premise `WeatherTick` values, or a `WeatherBatch`. Its
whole-fleet preflight validates per-premise length, every supplied tick's
physical bounds, every active premise's derived bounds, the presence of a tick
for every active external-weather dwelling, and exact UTC epoch equality for every active
premise before resizing results or mutating any dwelling, voltage, action,
equipment, RNG, or clock. One invalid premise rejects the whole call with zero
partial mutation and without latching `terminal_error`, so a retry with valid
ticks succeeds. Mixed-offset fleets require per-premise ticks (each matched
against its own premise's UTC epoch), and a broadcast tick fails closed
atomically when active premises are at different UTC instants. Inactive
dwellings, already failed by a panic or ended by a latched `terminal_error`, are
skipped without blocking ticks for active premises, while any tick supplied
for an inactive premise still undergoes physical validation.

### Checkpoint continuity

A file-free dwelling built with `WeatherInput::External` and a file-backed
dwelling stepped with a one-shot `WeatherTick` record the raw tick that drove
the most recent completed step in `DwellingCheckpoint::last_external_weather`,
including any authoritative optional fields such as `dew_point_c`, and the
sticky `DwellingCheckpoint::weather_tick_override` records whether any
accepted tick drove the saved run. Restore re-evaluates that historical tick
at the preceding step to rebuild `latest_env` bitwise, and a following
file-driven step clears `last_external_weather` while keeping
`weather_tick_override` set. The recorded tick is never reused as the next
step's runtime input: an external-weather dwelling still requires a fresh tick
matching the current UTC epoch on every step. `restore_building_state` resets
to the step-0 baseline and clears both the recorded tick and the sticky
override. `CHECKPOINT_VERSION` is 45 for these fields, and `SteppableFleet`
snapshots preserve the same continuity across restore.

### Sub-minute weather at `dt = 1 s`

Hourly weather at sub-hour steps uses shared lazy hourly blocks bounded at
four 900-row slots per grid, and surface-independent forcing uses bounded lazy
forcing blocks once its eager table estimate exceeds 32 MiB. Explicit eager
materialization remains available behind the checked 64 MiB weather and
32 MiB forcing limits. Generated default schedules stay compact at 3600 s and
upsample by holding each source row across its run steps, and IANA daylight
saving tails use a bounded single-flight cache. These paths keep `dt = 1 s`
runs within bounded memory without changing the canonical interpolation,
solar, psychrometric, or schedule values at any resolution.

---

## Source Files

| File | Purpose |
|------|---------|
| `hares-input/src/epw.rs` | EPW parser, Clark-Allen sky temp, DOE-2 ground temp |
| `hares-input/src/psm3.rs` | PSM3/NSRDB parser, sub-hourly native solar |
| `hares-input/src/tmy3.rs` | TMY3 CSV parser |
| `hares-input/src/external_weather.rs` | `WeatherTick`, annual climate summary, external config |
| `hares-input/src/weather.rs` | WeatherTimeSeries, WeatherFormat dispatch, resampling, lazy hourly blocks |
| `hares-input/src/forcing.rs` | Surface-independent forcing table and lazy block builder |
| `hares-input/src/cache.rs` | Single-flight caches shared by weather, forcing, and parsed-input layers |
| `hares-core/src/environment.rs` | EnvironmentManager, offset alignment, DST schedule indexing |
| `hares-physics/src/solar.rs` | Solar position (Spencer), Perez tilted irradiance |
| `hares-physics/src/psychrometrics.rs` | Humidity ratio, wet-bulb, enthalpy |
| `hares-physics/src/water_mains.rs` | Burch-Christensen mains water temperature |
| `hares-types/src/environment.rs` | WeatherState, SurfaceIrradiance, ZoneState |
