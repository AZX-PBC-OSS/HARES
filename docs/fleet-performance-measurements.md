# Fleet Performance Measurements and Memory Calibration

This page records the measured fleet memory calibration at HEAD that pins the
fleet memory-accounting charge. All measurements are process diagnostics, not
runtime admission checks: `VmHWM` and `RSS` are read once after each workload
through `hares_types::process_memory()` (`/proc/self/status` `VmRSS`/`VmHWM`,
checked KiB-to-bytes conversion), and no test asserts a wall-clock or RSS
threshold.

## Resident Memory Calibration

Measured at HEAD on Linux x86_64 with the pinned Rust 1.99.0 toolchain, the
`bench` profile (release inherited, `lto = "thin"`, `codegen-units = 16`), and
`cargo bench --locked -p hares-core --bench fleet`. The one-shot driver is
`HARES_FLEET_CALIBRATE_MATRIX=1`: its parent process spawns one fresh
`current_exe()` child per cell via `HARES_FLEET_CALIBRATE_CELL`, runs three
paired rounds in fresh processes, and reports the median of each cell. Every
cell runs the explicit `Fast` physics profile. Resident cells build all homes
with `SteppableFleet::from_configs`, measure retained RSS immediately after
construction (before the snapshot), then capture and drop one full
`snapshot_state(None)` frame for the snapshot size and the final `VmHWM`.
Streaming cells build `Fleet::from_buildings` and run `Fleet::simulate` at
`Frequency::Hourly`, `Selection::Verbosity(0)`, chunk size 64, measuring its
`fold_bytes` (`aggregate + covered_weight`) and `result_bytes` (fold + homes
table + home result rows). Shared-baseline cells parse one home's inputs and
freeze one `DwellingBlueprint` without building a dwelling.

### Fixture provenance

- **base**: `tests/fixtures/hpxml/ochre_samples/base.xml` (conditioned basement
  plus slab), a 15-minute synthetic schedule (`write_schedule_csv_days`,
  starting 2021-01-01 at UTC-7), a synthetic constant-19 C EPW
  (`write_weather_epw`), and the shipped `python/hares/defaults`; 900 s or 60 s
  as listed, warm-up disabled, no per-home reports.
- **kiva**: the same schedule, weather, and defaults with
  `tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml`
  (conditioned basement plus garage, two coupled slab/foundation Kiva ground
  domains).
- **multi-zone**: `tests/support/multizone_fixture.rs` over the
  `cz2a_gas_furnace_ac_res_wh` HPXML with the canonical three-zone manifest
  (two conditioned indoor zones and one floating unconditioned sunroom), two
  per-zone `IdealHVAC` systems, its schedule and Denver EPW, shipped defaults,
  start 2024-01-15.
- **dst**: `tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh` building and
  schedule (the building declares `<DSTObserved>true</DSTObserved>` with a
  March 12 to November 5 window), Denver EPW, a three-day run starting
  2023-03-11 that crosses the March 12 transition.
- **ev**: the same `cz2a` building XML with `<Vehicles><Vehicle>...` (60 kWh
  BEV) and `<ElectricVehicleChargers><ElectricVehicleCharger>...` (Level 2,
  7200 W) appended under `<Systems>`, its schedule, and Denver EPW.
- **pv**: `tests/fixtures/parity/cz4a_pv_only` building and schedule with its
  4 kW PV system, Denver EPW, and shipped defaults.
- **shared/heterogeneous inputs**: base resident/streaming homes share one
  parsed schedule path; the heterogeneous cell writes one rotated schedule file
  per home.
- **10k streaming**: ten thousand base homes at daily 900 s, shared inputs,
  eight workers, chunk size 64.

### Resident matrix (medians of three paired rounds, bytes)

| Cell | Archetype | Workload | Homes | Duration (s) | Res (s) | Workers | Inputs | Retained RSS (B) | Build peak (B) | VmHWM (B) | Snapshot (B) | Fold (B) | Result (B) | Shared estimate (B) |
|---|---|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| `base-resident-1-daily-900s-shared-w8` | base | resident | 1 | 86400 | 900 | 8 | shared | 27054080 | 27054080 | 27365376 | 8190 | 0 | 0 | 2459440 |
| `base-resident-10-daily-900s-shared-w8` | base | resident | 10 | 86400 | 900 | 8 | shared | 37273600 | 37273600 | 37548032 | 81396 | 0 | 0 | 2459440 |
| `base-resident-100-daily-900s-shared-w8` | base | resident | 100 | 86400 | 900 | 8 | shared | 79355904 | 79544320 | 81649664 | 813493 | 0 | 0 | 2459440 |
| `base-resident-1000-daily-900s-shared-w8` | base | resident | 1000 | 86400 | 900 | 8 | shared | 518692864 | 540475392 | 548737024 | 8134993 | 0 | 0 | 2459440 |
| `base-resident-10-daily-900s-shared-w1` | base | resident | 10 | 86400 | 900 | 1 | shared | 31506432 | 31506432 | 32051200 | 81396 | 0 | 0 | 2459440 |
| `base-resident-10-daily-900s-shared-w4` | base | resident | 10 | 86400 | 900 | 4 | shared | 35237888 | 35237888 | 35536896 | 81396 | 0 | 0 | 2459440 |
| `kiva-resident-10-daily-900s-shared-w8` | kiva | resident | 10 | 86400 | 900 | 8 | shared | 38256640 | 38256640 | 38555648 | 107136 | 0 | 0 | 2507070 |
| `kiva-resident-100-daily-900s-shared-w8` | kiva | resident | 100 | 86400 | 900 | 8 | shared | 87056384 | 87355392 | 90116096 | 1070893 | 0 | 0 | 2507070 |
| `multizone-resident-10-daily-900s-shared-w8` | multi-zone | resident | 10 | 86400 | 900 | 8 | shared | 51470336 | 51470336 | 51810304 | 127626 | 0 | 0 | 3416616 |
| `multizone-resident-100-daily-900s-shared-w8` | multi-zone | resident | 100 | 86400 | 900 | 8 | shared | 205971456 | 206737408 | 208076800 | 1275793 | 0 | 0 | 3416616 |
| `dst-resident-10-3day-900s-shared-w8` | dst | resident | 10 | 259200 | 900 | 8 | shared | 39936000 | 39936000 | 40099840 | 86706 | 0 | 0 | 3302233 |
| `dst-resident-100-3day-900s-shared-w8` | dst | resident | 100 | 259200 | 900 | 8 | shared | 110063616 | 110374912 | 111742976 | 866593 | 0 | 0 | 3302233 |
| `ev-resident-10-daily-900s-shared-w8` | ev | resident | 10 | 86400 | 900 | 8 | shared | 41119744 | 41119744 | 41275392 | 98246 | 0 | 0 | 3407351 |
| `ev-resident-100-daily-900s-shared-w8` | ev | resident | 100 | 86400 | 900 | 8 | shared | 115802112 | 115916800 | 117960704 | 981993 | 0 | 0 | 3407351 |
| `pv-resident-10-daily-900s-shared-w8` | pv | resident | 10 | 86400 | 900 | 8 | shared | 40599552 | 40599552 | 40718336 | 103976 | 0 | 0 | 3310803 |
| `pv-resident-100-daily-900s-shared-w8` | pv | resident | 100 | 86400 | 900 | 8 | shared | 115961856 | 116584448 | 118022144 | 1039293 | 0 | 0 | 3310803 |

### Streaming and shared-baseline matrix (medians of three paired rounds, bytes)

| Cell | Archetype | Workload | Homes | Duration (s) | Res (s) | Workers | Inputs | Retained RSS (B) | Build peak (B) | VmHWM (B) | Snapshot (B) | Fold (B) | Result (B) | Shared estimate (B) |
|---|---|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| `base-stream-100-daily-900s-shared-w4` | base | streaming | 100 | 86400 | 900 | 4 | shared | 34652160 | n/a | 34652160 | 0 | 99456 | 297016 | 2459440 |
| `base-stream-100-daily-900s-hetero-w4` | base | streaming | 100 | 86400 | 900 | 4 | heterogeneous | 35246080 | n/a | 35246080 | 0 | 99456 | 297016 | 2459444 |
| `base-stream-10-daily-60s-shared-w8` | base | streaming | 10 | 86400 | 60 | 8 | shared | 37679104 | n/a | 37679104 | 0 | 99456 | 225736 | 2459440 |
| `base-stream-10-annual-900s-shared-w8` | base | streaming | 10 | 31536000 | 900 | 8 | shared | 92721152 | n/a | 92721152 | 0 | 1574016 | 1700296 | 4695856 |
| `base-stream-1-annual-60s-shared-w8` | base | streaming | 1 | 31536000 | 60 | 8 | shared | 38903808 | n/a | 67436544 | 0 | 1574016 | 1693168 | 4695856 |
| `base-stream-10000-daily-900s-shared-w8` | base | streaming | 10000 | 86400 | 900 | 8 | shared | 60313600 | n/a | 60313600 | 0 | 99456 | 9891920 | 2459440 |
| `shared-baseline-base` | base | shared-baseline | 1 | 86400 | 900 | 1 | shared | 20123648 | n/a | 20123648 | 0 | 0 | 0 | 5437202 |
| `shared-baseline-kiva` | kiva | shared-baseline | 1 | 86400 | 900 | 1 | shared | 20484096 | n/a | 20484096 | 0 | 0 | 0 | 5484859 |
| `shared-baseline-multizone` | multi-zone | shared-baseline | 1 | 86400 | 900 | 1 | shared | 23642112 | n/a | 23642112 | 0 | 0 | 0 | 7143850 |
| `shared-baseline-dst` | dst | shared-baseline | 1 | 86400 | 900 | 1 | shared | 21680128 | n/a | 21680128 | 0 | 0 | 0 | 6975442 |
| `shared-baseline-ev` | ev | shared-baseline | 1 | 86400 | 900 | 1 | shared | 22274048 | n/a | 22274048 | 0 | 0 | 0 | 7130332 |
| `shared-baseline-pv` | pv | shared-baseline | 1 | 86400 | 900 | 1 | shared | 21909504 | n/a | 21909504 | 0 | 0 | 0 | 6983984 |

### Retained slopes and shared-input baseline

Pairwise retained-RSS slopes over the median resident measurements:

| Series | From homes | To homes | Retained slope (B/home) |
|---|---:|---:|---:|
| `base-resident-daily-900s-shared-w8` | 1 | 10 | 1,135,502 |
| `base-resident-daily-900s-shared-w8` | 10 | 100 | 467,581 |
| `base-resident-daily-900s-shared-w8` | 100 | 1,000 | 488,152 |
| `kiva-resident-daily-900s-shared-w8` | 10 | 100 | 542,219 |
| `multizone-resident-daily-900s-shared-w8` | 10 | 100 | 1,716,679 |
| `dst-resident-3day-900s-shared-w8` | 10 | 100 | 779,195 |
| `ev-resident-daily-900s-shared-w8` | 10 | 100 | 829,804 |
| `pv-resident-daily-900s-shared-w8` | 10 | 100 | 837,358 |

The one-home to ten-home base interval includes one-time lazily initialized
process and allocator overhead, so the steady per-dwelling slope is read from
the larger size intervals. The independently measured unique-shared baseline
is the shared-baseline table: its retained RSS is 20,123,648 to 23,642,112 B
including the ~9 MB process baseline, and the shared-input estimator
(`ParsedInputs::estimated_memory_bytes` plus the frozen blueprint's resampled
weather/schedule and cloned input records) reports 5,437,202 to 7,143,850 B.
These shared bytes are fixed within a fleet and do not appear in the pairwise
slopes (they cancel between sizes), and are accounted separately by the
shared-input estimators.
Report rows are likewise separate: the measured `result_bytes` above are
reported directly (for example 297,016 B at 100 daily homes, 9,891,920 B for
10,000 streaming daily homes, and 4,695,856 B of shared inputs for an annual
weather handle). The RSS-based slopes already include the Rust allocator's
overhead and fragmentation residual; no additional invented factor is added.

Worker scaling at ten daily base homes: one worker retains 31,506,432 B
(build peak 31,506,432 B), four workers 35,237,888 B (35,237,888 B), and eight
workers 37,273,600 B (37,273,600 B). The schedule is shared at 900 s (snapshot
81,396 B per ten homes) and heterogeneous inputs at 100 daily homes retain
35,246,080 B versus 34,652,160 B for shared inputs, with the same 297,016 B
result, confirming streaming holds one chunk's documents rather than the whole
fleet's.

### Published charge and reserve guidance

`DEFAULT_PER_DWELLING_CHARGE_BYTES` is published in
`crates/hares-fleet/src/memory.rs` as `1,744,896` bytes (1.664 MiB,
`426 * 4 KiB` pages). Its derivation is the larger of the two recorded HEAD
three-round sittings' maximum median retained per-dwelling slopes: the earlier
sitting's multi-zone 10-to-100-home slope
`(209,051,648 - 52,011,008) / 90 = 1,744,896` B/home and this sitting's
1,716,679 B/home. Every other archetype's slope is lower (base 488,152 at
100-to-1,000 homes, Kiva 542,219, DST 779,195, EV 829,804, PV 837,358), so the
published upper envelope conservatively covers the measured archetypes and
sitting variance. It excludes shared inputs, report rows, and build transients,
which are accounted separately so they are not double counted.

Reserve guidance: the measured fixed per-process/build overhead above the
per-dwelling slope and process baseline is about 21.6 to 25.3 MB at eight
workers (for example, the 100-home multi-zone cell retains 205,971,456 B
against a 171,667,900 B per-dwelling charge, with 9,093,120 B already present
before construction; the 1,000-home base cell retains 518,692,864 B against a
488,152,000 B charge and 8,937,472 B pre-construction). Set an explicit
`fixed_reserve_bytes` of at least 32 MiB (33,554,432 B) for an eight-worker
fleet, plus any measured Python binding or custom-state overhead, rather than
relying on the per-dwelling charge to cover process-global pools and codec
transients.

## 10k Accounted-Budget and Shard/Merge Scale Evidence

Measured on Linux x86_64 with the pinned Rust 1.99.0 toolchain and the
`bench` profile (release inherited, `lto = "thin"`, `codegen-units = 16`)
via `cargo bench --locked -p hares-core --bench fleet` with
`HARES_FLEET_SCALE_10K_ONCE=1`. The driver runs each workload in its own
fresh `current_exe()` child so every `VmHWM` belongs to that workload alone;
no timestamp or memory value is a test threshold.

### Fixture provenance

Ten thousand `base` homes over
`tests/fixtures/hpxml/ochre_samples/base.xml` (conditioned basement plus
slab), one shared 24-hour 15-minute synthetic schedule
(`write_schedule_csv_days` starting 2021-01-01 at UTC-7), one shared
synthetic constant-19 C EPW (`write_weather_epw`), the shipped
`python/hares/defaults`, the `Fast` physics profile, 900 s steps, 24-hour
duration, no per-home reports, and one shared parsed input set. The streaming
report selects `Selection::Verbosity(0)` at `Frequency::Hourly`. The
accounted-budget runs declare a 512 MiB ceiling (536,870,912 B, the
calibrated 1,744,896 B per-dwelling charge, zero fixed reserve) and use
eight workers with requested chunk size 64.

### Accounted-budget 10k streaming run

| Workload | Homes | Wall (ms) | Budget (B) | Accounted (B) | Result (B) | Per-dwelling charge (B) | Fixed reserve (B) | VmHWM (B) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| budgeted `Fleet::simulate_with_options` | 10000 | 9723 | 536870912 | 8499456 | 8499456 | 1744896 | 0 | 61304832 |

The finished `FleetResult::memory_usage` reports the retained result bytes as
its accounted total after live homes, fold cells, shared inputs and checkpoint
transients are released; the budgeted run admitted every chunk under the
declared ceiling with no refusal.

### Sharded fragments and coordinator merge

The same ten thousand-home fixture is split into eight balanced contiguous
shards (1,250 homes each) with `FleetShardPlan::contiguous`; each producer
runs `Fleet::shard` then `Fleet::simulate_to_fragment` (eight workers, chunk
64, the same 512 MiB budget) into a fresh directory. A separate fresh
coordinator process runs `FleetShardPlan::merge_shards` with no `Fleet` or
dwelling configs and the same 512 MiB merge budget.

| Workload | Shards | Homes | Wall (ms) | `values.arrow` (B) | Total fragment disk (B) | VmHWM (B) |
|---|---:|---:|---:|---:|---:|---:|
| sharded `simulate_to_fragment` | 8 | 10000 | 7736 | 37366544 | 83643738 | 58109952 |
| `FleetShardPlan::merge_shards` | 8 | 10000 | 384 | n/a | n/a | 14057472 |

Per-shard producer wall times were 902 to 1035 ms (mean 966 ms) for 1,250
homes each. The total fragment disk footprint is the sum across all eight
fragment directories: `values.arrow` 37,366,544 B, `homes.arrow` 26,502,864 B,
`fields.arrow` 13,688,784 B, `periods.arrow` 6,004,560 B, `aggregate.arrow`
33,424 B, `covered_weight.arrow` 33,424 B, and `manifest.json` 14,138 B. The
coordinator merge produced a 10,000-row homes table (1,872,464 B in array
memory) and a 24-row, 6-column aggregate table (49,728 B, covered weight
49,728 B) in 384 ms.

This evidence covers the measured 10,000-home scale only; no million-meter
support is claimed until a separate synthetic million-meter sitting is run and
recorded.

## Staged Restore Prepare and Doorway Validation Measurements

Measured on the same Linux x86_64 host, pinned Rust 1.99.0 toolchain, and
`bench` profile via `cargo bench --locked -p hares-core --bench fleet_snapshot`
with `HARES_FLEET_RESTORE_TIMING_ONCE=1`. Each value is the median of 101
single-call timings in one fresh process after five warm-up calls; the driver
asserts only that each operation succeeds, never a wall-clock threshold.

### Fixture provenance

- **base**: the fleet snapshot bench's single home (`snapshot_configs`):
  `tests/fixtures/hpxml/ochre_samples/base.xml`, the shared 24-hour 15-minute
  synthetic schedule, constant-19 C EPW, shipped defaults, `Fast` profile,
  900 s steps, no reports, stepped eight steps before capture.
- **doorway**: `tests/support/multizone_fixture.rs` over
  `cz2a_gas_furnace_ac_res_wh` (three zones: living, bedroom, sunroom) with
  the canonical manifest, two per-zone `IdealHVAC` systems, and the
  `living-sunroom-arch` permanent doorway, stepped three steps at 900 s.
- **plain three-zone control**: the same three-zone fixture with the
  `[[doorways]]` table removed, stepped three steps.

### Timings (median nanoseconds)

| Fixture | Solver clone | `validate_snapshot` | Old thermal staging | `prepare_restore` | `prepare_restore` + `commit_restore` | Full `load_checkpoint` restore | `restore_building_state` |
|---|---:|---:|---:|---:|---:|---:|---:|
| base | 4730 | 660 | 9680 | 1430 | 1980 | 23100 | 6270 |
| doorway | 9130 | 20790 | 89320 | 31350 | 32890 | 74030 | 46310 |
| plain three-zone control | n/a | 1980 | n/a | n/a | n/a | n/a | n/a |

Old thermal staging is the former clone-based work reconstructed against
fresh HEAD through the live public APIs: a full `ThermalSolver::clone`, the
former duplicate `validate_snapshot`, and the clone's `restore_state`. The
staged column is `prepare_restore` followed by the infallible zero-allocation
`commit_restore`; `prepare_restore` alone is shown beside it. Environment
staging and interior-exchange capture are outside both columns because the
checkpointing path performs that work in both versions. The base staging
cost drops from 9,680 ns to 1,980 ns (7,700 ns saved, a 79.5% reduction); the
doorway staging cost drops from 89,320 ns to 32,890 ns (56,430 ns saved, a
63.2% reduction). No legacy measurements are reused.

### Doorway Validation Cost

The doorway validation path costs 20,790 ns on the doorway fixture minus the
1,980 ns `validate_snapshot` of the same three-zone fixture without a doorway:
18,810 ns per doorway restore, of which a bare solver clone alone is 9,130 ns.
That is about 57% of the doorway's 32,890 ns thermal prepare+commit, about 25%
of a 74,030 ns full doorway `load_checkpoint` restore, and 0.019 ms in absolute
terms on a checkpoint/resume operation rather than a per-step path.

The measured absolute cost is 18.8 microseconds per doorway restore, and the
existing doorway proof is unchanged. It is not material enough to justify
replacing the validation path with validation scratch: the current path stays
as shipped, and the doorway suite remains the authoritative bitwise
factorization and ideal-gain proof.
