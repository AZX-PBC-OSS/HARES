# External EnergyPlus Runtime and Memory Benchmark

This page defines the opt-in harness for a reproducible paired runtime and
memory comparison between HARES and EnergyPlus. It is a speed and memory
record, not a parity gate: it does not replace or relax the accuracy criteria
in [validation](validation.md) or [PHYSICS_DECISIONS](PHYSICS_DECISIONS.md).

No EnergyPlus or OpenStudio binary is installed on the development host at
this stage, so there are **no EnergyPlus wall-clock, CPU, warm-up or peak-RSS
figures yet**, and no `docs/eplus-benchmark-record.json` is committed.
`scripts/bench_energyplus.py check-tools` reports missing binaries with the
paths it searched. A record is written only after a real measured run.

## Scope and non-goals

The harness:

- validates a pinned fixture manifest and its SHA-256 hashes;
- prepares per-run copies of HPXML, schedules, weather and IDF inputs without
  editing cached originals;
- reconstructs an EPW file from the public 8-column ResStock/NZERTF CSV with
  documented synthesis and provenance;
- runs one fresh process per engine per fixture per repeat, alternating engine
  order and pinning thread pools to one thread;
- records host, tool, generator, fixture and sample provenance in a versioned
  JSON record, including actual OpenStudio/OpenStudio-HPXML generator identity
  and cached ResStock OSM/metadata identity;
- validates generated/cached IDF `RunPeriod` and schedule references, matched
  warm-up fields, and outdoor dry-bulb alignment against the source weather
  CSV before timing;
- applies one explicit output channel contract per mode to both engines and
  verifies the HARES child actually returned the required report columns;
- provides the descriptive annual output comparison schema and classifier
  (`comparable`, `known-difference` and `not-comparable` labels) for
  caller-supplied annual values; automated annual output extraction from
  EnergyPlus SQLite, HARES reports and published truth parquet is not yet
  wired, so live records carry an empty `output_comparison` and unset
  `output_hash` and reports state that explicitly.

Non-goals:

- no EnergyPlus installation, download, container build or live run in the
  default test suite;
- no wall-clock pass/fail gate in CI, and no change to the Criterion benches;
- no changes to accuracy tolerances, HARES physics, calibration thresholds or
  EnergyPlus model behavior;
- no claim that a reconstructed EPW reproduces ResStock's unreleased internal
  AMY EPW, or that a new OpenStudio-HPXML translation is NIST's internal
  NZERTF model.

## Fixture manifest

`benchmarks/eplus/fixtures.toml` is the single source of fixture identity,
paths, hashes, warm-up controls and toolchain pins. Paths are explicit or
resolved from `XDG_CACHE_HOME` (falling back to `~/.cache`) and
`HARES_CALIBRATION_SYSTEM`; no home-directory path is hardcoded. Unknown or
missing keys, path escapes and hash mismatches fail closed.

| Fixture | Source | Modes | Start / duration / step | Climate site | Weather provenance |
|---|---|---|---|---|---|
| `resstock_2025_1_bldg0008590` | ResStock 2025.1 | `matched_hpxml`, `published_idf_replay` | 2018-01-01 / 365 d / 900 s | Houston, TX, 32 m station elevation | `reconstructed_amy2018_epw` |
| `resstock_2025_1_bldg0000079` | ResStock 2025.1 | `matched_hpxml`, `published_idf_replay` | 2018-01-01 / 365 d / 900 s | Phoenix, AZ, 346 m | `reconstructed_amy2018_epw` |
| `resstock_2025_1_bldg0007014` | ResStock 2025.1 | `matched_hpxml`, `published_idf_replay` | 2018-01-01 / 365 d / 900 s | Baltimore, MD, 47 m | `reconstructed_amy2018_epw` |
| `resstock_2025_1_bldg0048767` | ResStock 2025.1 | `matched_hpxml`, `published_idf_replay` | 2018-01-01 / 365 d / 900 s | Los Angeles, CA, 56 m | `reconstructed_amy2018_epw` |
| `resstock_2025_1_bldg0462437` | ResStock 2025.1 | `matched_hpxml`, `published_idf_replay` | 2018-01-01 / 365 d / 900 s | Phoenix, AZ, 346 m | `reconstructed_amy2018_epw` |
| `nzertf_y1` | synthesized NIST NZERTF Year 1 inputs | `matched_hpxml` | 2001-01-01 / 365 d / 900 s (15-minute override) | Gaithersburg, MD, 134 m | `reconstructed_nzertf_hybrid_epw` |

All fixtures declare the same matched-run warm-up controls: loads tolerance
`0.04`, temperature tolerance `0.4` C, minimum `1` day and maximum `40` days.
In `matched_hpxml`, EnergyPlus `Building` fields and HARES `WarmupConfig`
receive those values. Replay preserves the cached IDF fields instead, including
its blank maximum/minimum day fields and therefore the EnergyPlus defaults of
25/1 days. The shared output mode is `annual_and_timestep` (SQLite tabular
output plus 15-minute zone and meter requests).

Weather-station elevation is written to the EPW `LOCATION` header. In
`matched_hpxml`, `_normalize_hpxml` does not rewrite HPXML site fields, so
pinned OpenStudio-HPXML v1.9.1 sets IDF `Site:Location` from the HPXML
building-site latitude, longitude and elevation (converting elevation from
feet to metres and retaining it via `setKeepSiteLocationInformation(true)`),
whereas the HARES child receives the manifest station latitude, longitude,
elevation and UTC offset as an explicit `SiteLocationOverride`, matching the
reconstructed EPW header. All six currently pinned fixtures have HPXML
building-site values that coincide with their manifest stations: Phoenix
`1135.2 ft` is `346 m`, NZERTF `439.63 ft` is `134 m` (its value is feet, not
metres), and the other fixtures likewise match their station latitude,
longitude and elevation. Custom matched fixtures must preserve that agreement;
mixing different station and building-site values would change the synthesized
pressure and sky model.

## Version and toolchain matrix

The cached ResStock models declare EnergyPlus `Version 24.2`, OpenStudio
`3.9.0` in `in.osm`, and HPXML schema 4.0. The manifest pins the compatible
toolchain:

| Arm | EnergyPlus | OpenStudio | OpenStudio-HPXML | Inputs |
|---|---|---|---|---|
| Cached ResStock replay and matched arm | 24.2.0 | 3.9.0 | 1.9.1 | ResStock 2025.1 HPXML/IDF, 2018 AMY weather |
| NZERTF matched arm | 24.2.0 | 3.9.0 | 1.9.1 | Hand-built HPXML, synthesized Year 1 weather |
| Current toolchain arm (later, separately labeled) | 25.2.0 | 3.11.0 | 1.13.0 | HPXML v5-compatible copy; not a replacement for the 24.2 arm |
| Development reference | 26.2.0 | - | - | Documentation and format cross-checks only |

Do not pair a current OpenStudio-HPXML release with an EnergyPlus version it
does not list as supported. Record the locally computed executable SHA-256 and
`energyplus -v` together; a release tag is not a substitute for a measured
binary hash.

### Provisioning and official assets

Provision toolchains outside the repository. These are the official release
assets recorded from the release metadata on 2026-12-28:

- EnergyPlus 26.2.0, Ubuntu 24.04 x86_64:
  `EnergyPlus-26.2.0-4bd7a1f26f-Linux-Ubuntu24.04-x86_64.tar.gz`,
  242,428,036 bytes, SHA-256
  `b848da8236482a2171a67d7eab00c82162105b653ffab3ae3b6c2217c433a8a1`.
- EnergyPlus 26.1.0, Ubuntu 24.04 x86_64: 240,273,063 bytes, SHA-256
  `b651f4197bfc147a0f66dc92c58895d1748bdadb7a0288145fa9d50375edfbca`.
- EnergyPlus 25.2.0, Ubuntu 24.04 x86_64: 238,640,956 bytes, SHA-256
  `4641bc1cb4fd94267eb0e66d8b84a3a2ecc6735fa8d5007206df265508e15f85`.
- EnergyPlus 24.2.0, Ubuntu 24.04 x86_64:
  `EnergyPlus-24.2.0-e7ecb2d53b-Linux-Ubuntu24.04-x86_64.tar.gz`,
  193,073,319 bytes (the `v24.2.0a` re-release is 193,074,257 bytes). The
  release API carries no digest for 24.2; compute and record the local
  SHA-256.
- OpenStudio 3.11.0, Ubuntu 24.04 x86_64:
  `OpenStudio-3.11.0+241b8abb4d-Ubuntu-24.04-x86_64.tar.gz`,
  400,204,960 bytes.
- OpenStudio-HPXML v1.13.0 (`OpenStudio-HPXML-v1.13.0.zip`, 15,537,792 bytes)
  pairs OpenStudio 3.11.0, EnergyPlus 25.2.0 and HPXML 5.0. v1.9.1 pairs
  OpenStudio 3.9.0, EnergyPlus 24.2.0 and HPXML 4.0.

Sources: <https://energyplus.net/epupdate.htm>,
<https://github.com/NatLabRockies/EnergyPlus/releases>,
<https://github.com/NatLabRockies/OpenStudio/releases>,
<https://github.com/NatLabRockies/OpenStudio-HPXML/releases>, and
<https://openstudio-hpxml.readthedocs.io/en/latest/usage_instructions.html>.
EnergyPlus CLI flags follow the vendored
`vendors/EnergyPlus/doc/running-energyplus-from-command-line.md`:
`energyplus -w weather.epw -d output_dir -j 1 input.idf`, where `-j 1`
requests one thread (it currently only affects ground-heat-exchanger g-function
generation, which is why the harness also pins thread-pool environment
variables).

### Operator commands and replay smoke

List and verify the pinned inputs, then check the external tools:

```sh
uv run --no-sync python scripts/bench_energyplus.py fixtures --check
uv run --no-sync python scripts/bench_energyplus.py check-tools
```

The replay arm needs EnergyPlus but not OpenStudio. It stages the cached
`in.idf` unchanged apart from the explicit benchmark output requests, so its
run period and warm-up fields stay exactly as published; `prepare` fails
closed if the manifest `start_time` or `duration_days` disagrees with the
cached IDF `RunPeriod`. A one-day manifest override is therefore not a valid
replay smoke. Run the cached Phoenix model through the real CLI path:

```sh
uv run --no-sync python scripts/bench_energyplus.py prepare \
  --fixture resstock_2025_1_bldg0462437 \
  --mode published_idf_replay \
  --work-dir /tmp/eplus-smoke
uv run --no-sync python scripts/bench_energyplus.py run \
  --fixture resstock_2025_1_bldg0462437 \
  --mode published_idf_replay \
  --prepared-dir /tmp/eplus-smoke \
  --engines energyplus --repeats 1 \
  --record-out /tmp/eplus-smoke-record.json
uv run --no-sync python scripts/bench_energyplus.py report \
  --record /tmp/eplus-smoke-record.json
```

`published_idf_replay` is EnergyPlus-only: omitting `--engines` selects only
`energyplus`, and selecting `hares` for replay is rejected. HARES comparison
runs must use `matched_hpxml` (whose default engine list is both engines).
The replay smoke must complete and produce valid warm-up evidence before any
benchmark campaign. Remove `/tmp/eplus-smoke` before rerunning `prepare`, which
requires an empty work directory.

## Weather reconstruction caveat

The public ResStock AMY2018 and NZERTF Year 1 files are 8-column CSVs, not
EnergyPlus EPWs. `scripts/eplus_weather.py` converts them strictly with the
same synthesis cascade HARES applies at CSV parse time:

- Dry bulb, relative humidity, wind speed, wind direction, GHI, DNI and DHI
  are copied hour for hour. The real header uses `Dry Bulb Temperature [°C]`
  (degree sign) and stamps rows at the end of the hour.
- Dew point uses August-Roche-Magnus:
  `alpha = ln(clamp(RH, 0.1%, 100%) / 100) + 17.67 T / (243.5 + T)` and
  `T_dp = 243.5 alpha / (17.67 - alpha)`.
- Station pressure uses the ISA standard atmosphere at station elevation,
  `p = 101325 (1 - 2.25577e-5 z)^5.2558761` Pa.
- Daytime opaque sky cover (`GHI >= 25 W/m2`) is
  `10 * clamp(DHI / GHI, 0, 1)^2`. Dark runs of at most 48 hours interpolate
  between adjacent daytime estimates (or hold the nearest estimate at the file
  edge); longer dark runs and all-dark files take EnergyPlus's missing-data
  default of 5 tenths. Total sky cover mirrors this estimate.
- Horizontal infrared radiation is
  `epsilon_sky * sigma * T_db_K^4`, with Clark-Allen clear-sky emissivity
  `0.787 + 0.764 ln(T_dp_K / 273.15)` and the Walton cloud correction
  `epsilon_clear * (1 + 0.0224 N - 0.0035 N^2 + 0.00028 N^3)` for `N` tenths.
- Precipitation, snow depth, precipitable water, aerosol optical depth and
  illuminance are zero; visibility is 10 km, ceiling height 77777 m, present
  weather observation 9, present weather codes 999999999, days since last
  snowfall 88 and albedo 0.2.

Every row count, timestamp sequence, numeric range and station field is
validated; malformed input fails closed. The result is a complete 8760-row
(8784-row leap) EPW whose `DATA PERIODS` start and end dates include the source
year, as EnergyPlus requires when `Treat Weather as Actual` is `Yes`. HARES
consumes the pinned source CSV directly through its native ResStock weather
path, while EnergyPlus consumes the reconstructed EPW; this avoids imposing
different `DATA PERIODS` header rules on either engine while giving both the
same measured rows and synthesis cascade. Both the source CSV and EPW SHA-256
values are recorded. The EPW's provenance, including pressure and synthesis
methods, is stored in `prepared.json`. It cannot be bit-identical to ResStock's
unreleased internal AMY EPW. Citations: EnergyPlus ERM 26.1,
"Climate Calculations": Sky Radiation Modeling and Weather File Solar
Interpolation; EnergyPlus I/O Reference 26.1, Weather Data.

## Output modes and channel contract

`scripts/eplus_outputs.py` is the single per-mode contract for both engines.
The child receives both the mode and its HARES verbosity, and the verifier
checks the returned report columns against the mode contract.

| Mode | HARES report | EnergyPlus requests | Logical channels |
|---|---|---|---|
| `native_default` | memory report at verbosity `0` | none added; cached/generated IDF defaults unchanged | native defaults only; not a cross-engine channel comparison |
| `minimal_annual` | memory report at verbosity `4` | `Output:SQLite, SimpleAndTabular` plus `RunPeriod` meters/variables | annual total/net electricity, PV, natural gas, delivered heating/cooling, DHW, conditioned-space mean indoor temperature |
| `annual_and_timestep` | memory report at verbosity `4` | same SQLite/annual requests plus `Timestep` meters/variables | all annual channels plus 15-minute total/net electric, PV, gas, delivered heating/cooling, DHW and indoor temperature |

The EnergyPlus request set uses `Electricity:Facility`,
`ElectricityProduced:Facility`, `NaturalGas:Facility`,
`WaterSystems:Electricity`, `WaterSystems:NaturalGas`,
`Zone Mean Air Temperature`, and `Zone Air System Sensible
Heating/Cooling Energy` (annual) or `Rate` (timestep). HARES verbosity `4`
emits the common columns (`Total Electric Power (kW)`, `Total Gas Power
(therms/hour)`, `PV End Use Electric Power (kW)` when PV exists, delivered
HVAC columns, end-use/DHW columns and `Temperature - Indoor (C)`); its memory
report is timestep-native in this build, so `minimal_annual` narrows the
EnergyPlus request frequency while HARES still returns its timestep table.
The child records `output_mode`, `report_verbosity`, `report_columns`,
`output_bytes` and `vm_hwm_kib`; a missing required column or mismatched mode
fails the sample. Never mix different output modes in one comparison row.

## Protocol and formulas

1. `prepare` copies HPXML, schedule and weather into a fresh work directory,
   rewrites `SchedulesFilePath` and `EPWFilePath`, normalizes
   `SimulationControl` to the manifest start, duration and timestep, converts
   the weather CSV to EPW, and stages the IDF. For `matched_hpxml` it
   generates the IDF with the pinned OpenStudio-HPXML toolchain, checks the
   actual OpenStudio and OpenStudio-HPXML versions/hashes, then applies the
   common run period, actual-weather mode, warm-up controls and output
   requests. Because the reconstructed EPW declares no daylight-saving
   period, matched runs also set EnergyPlus `Use Weather File Daylight Saving
   Period` to `No`, remove any `RunPeriodControl:DaylightSavingTime` object,
   rewrite HPXML `DSTObserved` to `false`, and set HARES `daylight_saving` to
   `off`; both engines therefore evaluate schedules in local standard time
   rather than applying HPXML DST on only one side. For `published_idf_replay`
   it copies the cached IDF unchanged apart from adding the explicit output
   requests: it does not rewrite `Building` warm-up controls or `RunPeriod`,
   and the cached `RunPeriod` must match the manifest start/duration. Both modes check IDF `Version`,
   `Timestep`, `RunPeriod`, and every `Schedule:File` reference (inside the
   prepared directory and pointing at the prepared schedule with matching
   minutes per item, a valid 1-based column number within the schedule header,
   and a non-negative rows-to-skip count with data rows present), and requires
   at least one `Schedule:File` so the staged schedule cannot be silently
   ignored. `matched_hpxml` also verifies any unavailable-period flag columns
   against HPXML `<UnavailablePeriods>`, stages a v1.9.1-compatible schedule
   for generation, preserves the generator-processed `in.schedules.csv`, and
   checks that the processed schedule did not change any staged load column. A dry-bulb/timestamp alignment preflight compares the
   prepared EPW to its source 8-column CSV (max dry-bulb difference <= 0.05 C
   and full requested run coverage) during `prepare` and again before timing
   in `run`. Only files consumed by the selected mode are required, and a
   failed preparation cleans its partial outputs without deleting a caller's
   pre-existing empty work directory.
2. `run` first executes one untimed warm-up run per selected engine and
   discards it, then executes one fresh child process per engine per fixture
   per timed repeat. Repeat 1 runs HARES then EnergyPlus; repeat 2 reverses
   the order. Each child
   receives `OMP_NUM_THREADS=1`, `OPENBLAS_NUM_THREADS=1`,
   `MKL_NUM_THREADS=1` and `RAYON_NUM_THREADS=1`, and EnergyPlus receives
   `-j 1`. `published_idf_replay` is EnergyPlus-only and rejects HARES.
3. Wall time is measured with `time.perf_counter_ns` around the child. CPU
   user and system time and `wait4` peak RSS come from `os.wait4` child
   rusage (`peak_rss_mib` / `peak_rss_source`: `wait4_ru_maxrss_kib` on Linux,
   `wait4_ru_maxrss_bytes` on macOS). The HARES child also reads its own
   `/proc/self/status` `VmHWM` where available (Linux), reported as
   `vm_hwm_mib` with source `proc_self_status_vmhwm_kib`; on platforms without
   `/proc` and for EnergyPlus (no wrapper) `vm_hwm_mib`/`vm_hwm_source` are
   null. Neither reading is baseline subtracted. If
   `cpu_total_s / wall_s` exceeds 1.5, the sample is marked failed rather than
   presented as single-threaded. The 1.5 bound allows headroom for clock-domain
   skew between the wall and `wait4` rusage CPU readings on the documented WSL2
   host while still rejecting genuinely multithreaded children.
4. A timeout kills the child process group, reaps it, removes the temporary
   output directory in `finally`, and records a failed sample. A nonzero exit
   or missing `eplusout.end`, `.eio` or `.err` is recorded as failed and never
   averaged into a success. A non-converged warm-up fails the sample
   symmetrically in both engines with failing zone/check/cap or HARES warm-up
   outcome details, and is excluded from summary statistics and paired ratios;
   severe errors unrelated to warm-up non-convergence also fail the sample.
   Each sample records `output_bytes` (sum of EnergyPlus output-file bytes
   before cleanup, or the HARES report table's `polars_estimated_size_bytes`);
   the fixture snapshot records the first successful sample's `output_bytes`
   and `output_write_timed = true` because both engines write/compute their
   requested outputs inside the timed process.
5. For successful samples the summary reports median, minimum, maximum and MAD
   (median absolute deviation), plus:
   - `cpu_hours_per_million_home_years = 1_000_000 * median_cpu_s / 3600`;
   - `wall_hours_per_million_at_effective_cores = cpu_hours_per_million / effective_cores`;
   - `memory_gib_per_1000_live_homes = median_peak_rss_mib * 1000 / 1024`
     (a per-1,000-live-homes figure, not a fictional million-home resident
     set).
6. Paired ratios are the median of per-repeat HARES/EnergyPlus ratios where
   both engines succeeded on the same repeat. Throughput extrapolation assumes
   independent homes, linear scaling with effective cores, and no contention
   or shared I/O bottleneck.

Run at least three timed repeats per fixture on a quiet host and keep host,
load average, disk and tool provenance attached to the record.

## Output comparison and known differences

`compare_annual_outputs` classifies each annual channel without applying any
pass/fail threshold. Automated extraction of annual values from EnergyPlus
SQLite, HARES reports and published truth parquet is not yet computed in live
runs: live records keep `output_comparison` empty and `output_hash` unset, and
the Markdown report states that explicitly instead of omitting the section. The
classifier below operates on caller-supplied channel values:

- `comparable`: same definition and matched inputs, such as annual total site
  electricity, net electricity, PV, natural gas, domestic hot water and mean
  indoor temperature.
- `known-difference`: real model or accounting differences, including HARES
  post-DSE delivered loads versus EnergyPlus pre-DSE equipment delivery,
  reconstructed weather, OpenStudio-HPXML translation differences and
  unsupported NZERTF equipment.
- `not-comparable`: a missing or incompatible channel. A missing value is
  reported as absent, never as zero.

The `output_hash` helper produces a canonical SHA-256 over selected annual
values, and each run sample carries that field (null in live records until
annual outputs are extracted, so repeat equality becomes visible when measured
runs are recorded). Hash equality is an output-consistency check, not an
accuracy verdict. Existing accuracy gates remain in the calibration
repository.

When annual values are supplied for `published_idf_replay`, the classifier
reports the harness EnergyPlus run's annual totals side by side with the stored
published truth parquet so the weather-reconstruction delta is visible. With
`published_replay=True`, `abs_diff` and `rel_diff` use EnergyPlus minus
published truth and the row is a `known-difference`, not a parity failure. A
matched run with missing HARES values stays `not-comparable`.
Replay records include the cached OSM `OS:Version` and a ResStock provenance
entry with `release_prefix`, `building_id` and `metadata_row_hash` computed
from the manifest fixture identity over the cached file SHA-256 hashes; the
hash basis is recorded explicitly because no ResStock metadata parquet is
cached. Matched records include the executed OpenStudio version/executable
hash and the OpenStudio-HPXML version, workflow hash, source directory and
source-tree hash over all regular source files excluding `.git` metadata.

## Warm-up verification annex

No live EnergyPlus warm-up verification has been performed because no binary
is installed. The published truth parquet has no warm-up field and a
successful simulation status does not prove warm-up convergence.

`scripts/eplus_warmup.py` reads the exact EnergyPlus evidence formats:
`Environment,<name>,<type>,...` blocks and per-environment
`Environment:WarmupDays,<n>` records (EnergyPlus I/O Reference 26.1,
Simulation Parameters); the ten-field `Warmup Convergence Information` table
and optional detailed rows; and the `** Severe  **` non-convergence message
with its four `**   ~~~   **` comparison continuations (EnergyPlus ERM 26.1,
"Warmup Convergence"). The parser selects the single `RunPeriod` environment
for the acceptance verdict and retains `SizingPeriod` rows and severe messages
diagnostically, so design-day warm-up evidence is neither mistaken for a
run-period failure nor counted as an unrelated severe error. EnergyPlus
defaults are loads tolerance 0.04, temperature tolerance 0.4 C, minimum 1 day
and maximum 25 days. Matched runs override the cap to 40 days for both
engines; replay retains the cached model's cap.

When a binary is available, verify the cached `bldg0462437` model without
editing the cache:

1. Reconstruct an EPW from the public `G0400130_2018.csv` with station
   elevation 346 m.
2. Copy `in.idf` and `in.schedules.csv` to a temporary directory and run the
   nominal model with its blank Building cap (25 days) and with explicit caps
   30, 31 and 40.
3. For the neutralized variant, copy `home.xml` with both plug-load
   `UsageMultiplier` values changed from 0.84 to 1.0, rewrite its schedule and
   weather paths, and generate the neutral IDF with the pinned ResStock
   toolchain; verify the nominal generated IDF against the cached model before
   trusting the neutral one.
4. Parse each `.eio` and `.err` with `scripts/eplus_warmup.py`, recording exit
   status, severe count, `Environment:WarmupDays`, per-zone Pass/Fail checks,
   failing comparison values, whether the maximum-days cap was insufficient,
   and the corresponding HARES `health.warmup` values from matching HPXML and
   `WarmupConfig(max_days=25/31/40)`.

A completed run with a warm-up severe error is non-converged even when
`eplusout.end` reports success. Report the result as an evidence annex; do not
change HARES warm-up criteria or the calibration strict-health policy from it.

## Unmeasured limitations and risks

- All EnergyPlus wall, CPU and peak-RSS figures are unmeasured; none may be
  inferred from published truth or HARES timings.
- The synthesized EPW fields (pressure, dew point, sky cover, infrared) are
  approximations; compare against TMY3 and truth deltas and label the result
  accordingly.
- Toolchain and model translations differ between EnergyPlus 24.2/OpenStudio
  3.9 and current releases; isolate arms and record hashes.
- NZERTF has no official NIST EnergyPlus model; a matched run measures speed
  of a new translation, not parity with NIST's internal model.
- WSL2 timing varies with host load and CPU frequency; use an idle host,
  interleaved repeats and recorded load provenance. The harness adds no
  wall-clock CI gate.
