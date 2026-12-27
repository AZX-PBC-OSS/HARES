# Weather Pipeline

How HARES ingests weather data, computes derived quantities, and delivers
per-timestep environmental state to equipment and solvers.

---

## Module Layout

```
hares-input/src/
|-- cache.rs            Bounded single-flight cache shared by weather and forcing grids
├── epw.rs              EPW file parser, sky temp, ground temp models
|-- forcing.rs          Surface-independent forcing table and lazy block builder
├── psm3.rs             NREL PSM3/NSRDB CSV parser (5/15/30/60-min native solar)
└── weather.rs          WeatherTimeSeries, WeatherFormat dispatch, resampling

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

### Unified Dispatch

**Entry point**: `hares-input::weather::parse_weather(path)`, auto-detecting format
and dispatches to the appropriate parser.

Detection logic (`detect_weather_format()`):
- `.epw` extension → EPW parser
- `.csv` extension → header sniffing:
  - Line 1 starts with `Source` + ≥10 fields, line 3 has temporal + solar columns → **PSM3**
  - Header contains `Dry Bulb Temperature` + `Global Horizontal Radiation` → **ResStock CSV**
- Other extensions → descriptive error

```rust
pub enum WeatherFormat {
    Epw,          // EnergyPlus Weather
    Psm3,         // NREL NSRDB PSM3 (SAM format)
    ResStockCsv,  // ResStock simplified CSV (AMY 2018, etc.)
}
```

Dwelling construction uses the unified entry point: `parse_weather(&config.weather_path)`.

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

### EPW Midpoint Shift

EPW data uses hour-ending convention. A 30-minute (1800 s) midpoint shift is
applied to align weather values with the center of each period, matching
pvlib/OCHRE convention. This ensures solar position is computed at the period
midpoint rather than the end.

### Offset Computation

For mid-year simulation starts, the annual offset into the weather series is:

```
seconds_into_year = ordinal0 × 86400 + h × 3600 + m × 60 + s   (ordinal0: 0 = Jan 1)
shifted = (seconds_into_year + year_secs − 1800) % year_secs
offset = shifted / step_secs
```

Weather wraps annually via modular indexing:
`idx = (current_step + weather_start_offset) % weather.len()`

Synthetic annual schedule offset uses the same pattern without the midpoint
shift. Explicitly timestamped schedules instead use elapsed seconds from their
first timestamp; see [Schedule Sources](schedule-sources.md#timestamp-addressing).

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

A file-free dwelling built with `WeatherInput::External` and a file-backed
dwelling stepped with a one-shot `WeatherTick` record the raw tick that drove
the most recent completed step in `DwellingCheckpoint::last_external_weather`,
including any authoritative optional fields such as `dew_point_c`. Restore
re-evaluates that historical tick at the preceding step to rebuild
`latest_env` bitwise, and a following file-driven step clears the field. The
recorded tick is never reused as the next step's runtime input: an
external-weather dwelling still requires a fresh tick matching the current UTC
epoch on every step. `restore_building_state` resets to the step-0 baseline
and clears the recorded tick.

---

## Source Files

| File | Purpose |
|------|---------|
| `hares-input/src/epw.rs` | EPW parser, Clark-Allen sky temp, DOE-2 ground temp |
| `hares-input/src/psm3.rs` | PSM3/NSRDB parser, sub-hourly native solar |
| `hares-input/src/weather.rs` | WeatherTimeSeries, WeatherFormat dispatch, resampling, lazy hourly blocks |
| `hares-input/src/forcing.rs` | Surface-independent forcing table and lazy block builder |
| `hares-input/src/cache.rs` | Bounded single-flight cache shared by weather and forcing grids |
| `hares-core/src/environment.rs` | EnvironmentManager, offset alignment, DST schedule indexing |
| `hares-physics/src/solar.rs` | Solar position (Spencer), Perez tilted irradiance |
| `hares-physics/src/psychrometrics.rs` | Humidity ratio, wet-bulb, enthalpy |
| `hares-physics/src/water_mains.rs` | Burch-Christensen mains water temperature |
| `hares-types/src/environment.rs` | WeatherState, SurfaceIrradiance, ZoneState |
