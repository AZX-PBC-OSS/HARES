# Validation & Verification

How HARES validates that its physics models, equipment simulations, and
whole-building results are correct.

HARES uses a layered validation strategy: individual physics functions
are checked against published reference values, equipment models are
compared against OCHRE as a pinned ballpark and differential reference, the
thermal envelope is validated against EnergyPlus and ASHRAE correlations,
analytical balances, and ASHRAE 140 (BESTEST) reference bands, and
conservation laws are enforced at runtime via invariant checks.

---

## Validation Layers

| Layer | What it validates | Reference source | Location |
|-------|-------------------|------------------|----------|
| [Physics properties](#physics-reference-values) | Psychrometrics, convection, infiltration, solar | ASHRAE HOF, PsychroLib, EnergyPlus, ISA 1976 | `hares-physics/tests/physics_validation_tests.rs` |
| [Equipment parity](#ochre-parity-tests) | HVAC, water heater, DER, loads | OCHRE ballpark reference | `hares-equipment/tests/*_parity.rs` |
| [Envelope validation](#envelope-oracle-tests) | Zone temperatures, thermal response, attic surface and zone balances, roof wiring | EnergyPlus/ASHRAE analytical balances and OCHRE ballpark reference | `tests/*_oracle.rs`, `crates/hares-envelope/tests/multi_zone_coupling.rs` |
| [Whole-building parity](#ochre-parity-tests) | End-to-end energy, power columns | OCHRE ballpark reference | `tests/python/test_ochre_parity.py` |
| [BESTEST](#bestest-ashrae-140) | Annual loads, peak temperatures | ASHRAE 140-2023 | `tests/bestest/` |
| [A3 acceptance](#the-normative-a3-acceptance-mode) | The normative software acceptance criteria (single-value ranges, the two dates' hourly comparisons, the minimum-case rule) | ASHRAE 140-2023 Addendum a | `tests/bestest/a3/` |
| [Empirical validation](#empirical-validation-ashrae-140-section-13) | ETNA measured-data integrity, acceptance kernel, and example-software cross-checks; HARES case comparison pending model surface | ASHRAE 140-2023 Addendum b Section 13 | `tests/etna/` |
| [Conservation laws](#conservation-of-energy) | Energy balance, temperature bounds | First principles | `hares-envelope/tests/solver_energy_conservation.rs` |
| [Runtime invariants](#runtime-invariants) | Per-timestep numerical sanity | First principles | `hares-core/src/invariants.rs` |

---

## Physics Fidelity Profiles

A run selects one physics fidelity profile through
`SimulationConfig.physics_profile` (top-level `physics_profile` in a
`SimulationConfig` TOML document, or `[simulation].physics_profile` inside a
dwelling/manifest `[simulation]` table; Rust `hares_input::PhysicsProfile`,
Python `SimulationConfig(..., physics_profile=...)`). The default is `accurate`; an
absent key resolves to `accurate`, and an unknown token fails closed naming
both accepted values. No environment variable, CLI flag, feature flag,
HPXML element, override key, or global selector changes the profile. The
profile is carried explicitly in config, run provenance, replay exports,
dwelling checkpoints, fleet snapshots, and golden manifests and headers;
one fleet aggregates one profile.

`fast` is an explicit typed opt-in that restores the legacy simplified
interior-exchange wiring inside the same solver. **In this release `fast` is
provisional and unadvertised: the committed measured validation envelope
records legitimate cases above the pre-registered ceilings, and the paired
resource campaign did not pass every wall/RSS acceptance comparison, so
`fast` makes no BESTEST, A3, EnergyPlus-parity, or performance claim.**
Accurate remains the correctness default; Fast is for callers who explicitly
accept its documented simplifications and is accepted publicly only after
the pre-registered validation gates pass.

### Profile matrix

| Area | `accurate` (default) | `fast` (provisional, unadvertised) |
|------|----------------------|-------------------------------------|
| Interior convection | Unified two-sided TARP per-step projection on every conditioned interior RC surface, with exact Schur/Norton surface reconstruction | Frozen ASHRAE Simple orientation films in the A-matrix; no per-step projection |
| Interior longwave | Exact-minus-linear T^4 StarMesh radiosity correction over an emitted multi-face enclosure | Baked 293.15 K linearized StarMesh conductances only |
| Window interior convection | Dynamic ISO 15099 interior natural convection per exterior glass node | Static U-factor decomposition interior film; no dedicated glass-node columns or exchange metadata |
| Interior-exchange wiring | Exact Schur/Norton injection and metadata on every eligible conditioned surface and adjacent indoor partition face; fails closed on missing wiring | Slab-only primary-interior Schur/Norton injection, no outer adjacent-face maps, two-path convection/radiation divider elsewhere |
| Floor-buoyancy projection | Retired as a separate mechanism; the unified two-sided TARP projection covers every conditioned interior surface and both signs of `delta_h` | Omitted; neither the retired slab floor-buoyancy projection nor the unified TARP projection runs |
| Shared physics | All non-profile physics (exterior skin/convection/longwave, solar, infiltration, multi-zone doorway mixing and partitions, ground coupling, ducts, HVAC, equipment, weather) | Identical shared physics in the same solver |
| Read-back | Effective built models report exact T^4 / TARP / ISO 15099 where eligible; zero-eligible categories report their effective linearized/frozen/static fallback | Linearized / frozen / static |
| Golden fixtures | All twelve committed golden manifests and headers explicitly declare `accurate` | Three committed Fast golden manifests and headers explicitly declare `fast` |
| Validation status | Existing ASHRAE 140 B8/A3, ETNA kernel and example-software, envelope oracle, parity, and golden coverage unchanged | Provisional; committed measured envelope records ceiling failures (Case 195, 395, and 950 cooling load/delivered energy and the delivered-energy active median), and the paired resource campaign records failing comparisons |

`accurate` is EnergyPlus-aligned interior exchange, not complete EnergyPlus
parity: the detailed double-pane cavity, glass-absorbed shortwave warming,
and the absorbed-zone shortwave split remain named model limitations. Every
active BESTEST metric sits inside its unchanged Annex B8 band, with Case 640
at 2676.354 kWh after the ASHRAE 140 Section 7.2.2.1.4 linear morning setback
recovery ramp ([`docs/PHYSICS_DECISIONS.md`](PHYSICS_DECISIONS.md)).

### Pre-registered Fast-vs-Accurate validation plan

The validation plan compares both profiles on identical inputs (same
release binary, inputs, weather, start, duration, resolution, warm-up,
reports, and seeds) across four corpora:

- **Corpus A:** the ten active BESTEST fixtures with their unchanged B8
  bands, strict witnesses, A3 Section 7 checks, and the ETNA kernel and
  explicit pending case disposition, plus the three live timestep
  convergence suites below.
- **Corpus B:** the NZERTF measured homes (Year 1 and Year 2), recorded
  without a silent re-baseline; the open NZERTF gaps keep their own owner.
- **Corpus C:** the ResStock 2025.1 Tier 1B 42-home corpus, with Tier 2
  when scheduled, under pinned EnergyPlus/OpenStudio-HPXML versions and
  published wall/RSS context.
- **Corpus D:** invariants, profile/scope checks, fail-closed wiring,
  determinism, zero steady-state allocation, and checkpoint/fleet behaviour.

All Fast-vs-Accurate metrics use the same complete comparison window and
timestamp-aligned hour bins on both profiles. Partial first/last bins are
allowed and use their actual simulated duration `w_ih` seconds; short windows
are never annualized. `A_ich` and `F_ich` are the nonnegative delivered HVAC
energy in kWh for channel `c` (`heating`, and `cooling` as a magnitude),
integrated from each profile's step power over exact step duration.
`Amean_izh` and `Fmean_izh` are duration-weighted hourly mean zone
temperatures, while free-float peak and minimum use every step sample. `S_i`
is gross site energy in kWh over the comparison window
(`gross_consumption_kwh + gas_energy.total_kwh_equivalent`, with absent gas
zero and PV not subtracted); only synthetic IdealHVAC fixtures with no
electric or gas meter columns use `S_i = E_heat_delivered +
E_cool_delivered` at COP = 1, and a present-but-zero meter column is not
treated as absent. The universal ratio rule is:

```text
ratio(n, d) = n / d       when d > 0
ratio(n, d) = 0.0         when n == 0 and d == 0
ratio(n, d) = +infinity   otherwise (n != 0 and d == 0), which fails
```

Empty required corpora or sample sets and non-finite inputs fail closed.
The pre-registered ceilings, fixed before measurement, are:

1. **A/B conditioned hourly load MBE per channel:** with
   `N_ic = sum_h (F_ich - A_ich)` (all simulated hours, including Fast
   energy in Accurate-zero hours) and `D_ic = max(sum_h max(A_ich, 0), 0.01
   * S_i)`, require `|ratio(N_ic, D_ic)| <= 0.10`. Metrics 1 and 4 are N/A
   only for the zero-HVAC free-float fixtures 600FF and 900FF, where both
   profiles must report exactly zero heating and cooling energy in every
   bin; metrics 2 and 3 still apply.
2. **A/B hourly zone-temperature RMSE per zone:** with `RMSE_iz = sqrt(
   sum_h w_ih * (Fmean_izh - Amean_izh)^2 / sum_h w_ih )`, require
   `RMSE_iz <= 0.5 K`.
3. **A/B free-float peak/min:** per zone over all step samples, require
   `|max(F_iz) - max(A_iz)| <= 1.5 K` and `|min(F_iz) - min(A_iz)| <= 1.5 K`.
4. **A/B conditioned per-end-use delivered HVAC energy:** for channel
   comparison-window energies `E_ic = sum_h A_ich` and `G_ic = sum_h F_ich`,
   require `ratio(|G_ic - E_ic|, max(E_ic, 0.10 * S_i)) <= 0.10` for every
   conditioned fixture, home, and channel, and require the median over
   channels with `E_ic > 0 || G_ic > 0` to be `<= 0.05`. The per-channel
   gate includes identically-zero inactive channels; the median excludes
   only channels where both profiles are zero, so an Accurate-zero /
   Fast-nonzero channel stays in the median.
5. **Corpus C per-home annual delivered HVAC energy:** with `E_i = sum_c
   E_ic` and `G_i = sum_c G_ic`, require
   `ratio(|G_i - E_i|, max(E_i, 0.01 * S_i))` to have corpus median
   `<= 0.10` and nearest-rank 95th percentile `<= 0.25`.
6. **Corpus C per-home annual gross site energy:** require
   `ratio(|S_fast_i - S_i|, S_i)` to have corpus median `<= 0.05`.
7. **Corpus C pooled indoor-temperature RMSE:** over all 42 homes, zones,
   and bins, with `w_izh` the duration weight,
   `RMSE_pool = sqrt( sum_izh w_izh * (Fmean_izh - Amean_izh)^2 / sum_izh
   w_izh )`, require `RMSE_pool <= 1.0 C`; per-home RMSE and nearest-rank
   p95 are published diagnostics. Corpus-C hourly load MBE/RMSE and
   near-zero end-use diagnostics are non-blocking and use the same ratio
   rule.

Median of an even-sized set is the mean of the two central sorted values;
nearest-rank p95 selects `sorted[ceil(0.95 * N) - 1]` (zero-based). Corpus C
contains exactly 42 homes. The declared envelope pins the maximum absolute
observed error per metric (including `|MBE|`, never a signed maximum),
with the corpus fingerprint, profile-contract version, build identity, and
date; a later result above those maxima or a changed corpus fingerprint fails
verification and requires an explicit decision/docs update.

### Measured validation results

The committed declared envelope
`tests/fixtures/profile-validation/fast-envelope.json` (schema version 1)
records the profile-keyed validation capture from 2027-01-02 under profile
contract `hares-profile-contract-1`, release build `0.1.0` at commit
`8add5581200d918c8b3230d13dc476cff5161e84` with `dirty: false`, `features: []`,
and `rustc 1.99.0 (b940084d7 2026-09-28)`. The recapture after the NZERTF
fixture correction updates the Corpus B fingerprint and the NZERTF measured
baselines from the prior frozen-corpus capture; the observed maxima, the
pre-registered ceiling verdict, and the non-blocking diagnostics carry forward
unchanged from that prior capture. The frozen
corpus SHA-256 fingerprints are:

| Corpus | SHA-256 |
|--------|---------|
| Corpus A | `5203da80aeb46672f339bf11a5ffa2ea1a2f677bdd4beb2fb0b888beb3b4390f` |
| Corpus B | `8bd4265b420ef4e578253a616641e8d14b97f6b579c06bec87dbf462f002f0bd` |
| Corpus C | `c19c0d3308255860dd9e90a0ea736db98523c76827dd22cb07205198c2fcaabd` |

The four NIST measured-baseline files carry their own SHA-256 fingerprints in
the same envelope. The committed-envelope test validates the schema,
fingerprints, finite nonnegative maxima, both NZERTF study years and profiles,
and the observed-ceiling verdict. A later result above those maxima or a
changed corpus fingerprint fails verification and requires an explicit decision
and docs update.

Pre-registered Fast-vs-Accurate ceilings against the observed maxima:

| Metric | Ceiling | Observed maximum | Verdict |
|--------|---------|------------------|---------|
| A/B hourly load `\|MBE\|` | `<= 0.10` | `0.361204` | FAIL: Case 395 cooling; Case 195 cooling `0.195886`; Case 950 cooling `0.158894` |
| A/B hourly zone-temperature RMSE | `<= 0.5 K` | `0.366535 K` | pass |
| A/B free-float peak delta | `<= 1.5 K` | `0.520856 K` | pass |
| A/B free-float minimum delta | `<= 1.5 K` | `0.285003 K` | pass |
| A/B per-channel delivered-energy ratio | `<= 0.10` | `0.361204` | FAIL: Case 395 cooling; Case 195 cooling `0.195886`; Case 950 cooling `0.158894` |
| A/B delivered-energy active median | `<= 0.05` | `0.067090` | FAIL |
| Corpus C delivered-energy median | `<= 0.10` | `0.071501` | pass |
| Corpus C delivered-energy nearest-rank p95 | `<= 0.25` | `0.128666` | pass |
| Corpus C site-energy median | `<= 0.05` | `0.037730` | pass |
| Corpus C pooled indoor-temperature RMSE | `<= 1.0 C` | `0.175076 C` | pass |

The envelope records `passed = false` with the complete failing-case list:
Case 395 cooling hourly load MBE and delivered-energy ratio `0.361204`, Case
195 cooling hourly load MBE and delivered-energy ratio `0.195886`, Case 950
cooling hourly load MBE and delivered-energy ratio `0.158894`, and the Corpus
A/B delivered-energy active median `0.067090`. No ceiling was widened
after measurement. Fast is therefore not accepted publicly and remains
provisional and unadvertised, with no BESTEST, A3, EnergyPlus-parity, or
performance claim.

#### Corpus A: BESTEST, A3, and ETNA

The ten active BESTEST cases ran against the unchanged B8 bands. Accurate is
inside every band, with Case 640 annual heating energy at `2676.354` kWh after
the ASHRAE 140 Section 7.2.2.1.4 linear setback recovery ramp (see
`docs/PHYSICS_DECISIONS.md`). Fast
stays inside the B8 bands for 395 heating and cooling, 600 cooling, 600FF peak
and minimum, 650 heating and cooling, 900 cooling, 900FF peak, 920 cooling,
and 950 heating; its outside-band distances (negative means below the lower
bound) are:

| Case | Metric | Fast value | B8 band | Fast distance |
|------|--------|------------|---------|---------------|
| 195 | annual heating load (kWh) | 4406.890 | 3951 to 4217 | +189.890 |
| 195 | annual cooling load (kWh) | 717.629 | 592 to 712 | +5.629 |
| 600 | annual heating load (kWh) | 4690.368 | 3993 to 4504 | +186.368 |
| 640 | annual heating energy (kWh) | 2858.657 | 2403 to 2682 | +176.657 |
| 900 | annual heating load (kWh) | 1922.952 | 1379 to 1814 | +108.952 |
| 920 | annual heating load (kWh) | 3680.512 | 2956 to 3607 | +73.512 |
| 950 | annual cooling load (kWh) | 807.305 | 586 to 707 | +100.305 |
| 900FF | minimum zone temperature (C) | 0.513 | 0.6 to 2.2 | -0.087 |

On the normative A3 Section 7 checks Fast stays inside all 10 single-value
ranges and 4 of 5 hourly time-series checks. The one outside case is Case 900
July 14, where the hourly RMSE is `0.142529 kWh` against the `0.0967 kWh`
limit (Pearson `0.978058` passes the `0.879` minimum).

The Corpus A ETNA disposition is `pending_model_surface` in both
`tests/fixtures/profile-validation/corpus-manifest.json` and the declared
envelope. Per-surface guard-zone boundary temperatures and per-surface
constant combined film coefficients are not expressible through the current
input surfaces: the engine's exterior boundary carries one shared outdoor
temperature, the films are engine-computed, and the synthetic fixture builder
constructs a single conditioned zone (see `tests/etna/mod.rs`). No ETNA
conformance claim is made for either profile. The untouched `tests/etna/`
suite continues to pin the measured data, thresholds, comparison kernel,
and example-software cross-checks without HARES case runs.

#### Corpus B: NZERTF measured baseline

`scripts/nzertf_measured_baseline.py` is the thin host-only adapter that
selects both profiles explicitly through the rebuilt extension, fails closed
unless the Python package, extension, and calibration modules resolve beneath
their declared workspace and calibration roots, logs the extension's
`build_info()` identity, asserts that each run's resolved-model readback
matches the requested profile, and delegates NIST probe mapping, fixed-EST
alignment, masks, channel reduction, and scoring to the established
calibration evaluator offline; it emits measurements without rewriting the
committed envelope. The committed envelope records the profile-keyed results,
NIST file hashes, and both masks for Year 1 and Year 2.

The adapter requires `HARES_CALIBRATION_SYSTEM` and resolves its cache from
`HARES_CACHE_DIR` or `$HOME/.cache/hares`; it writes `--output` atomically so a
failed run preserves an existing baseline. The manual invocation is:

```bash
export HARES_CALIBRATION_SYSTEM=/path/to/HARES_CALIBRATION_SYSTEM
export HARES_CACHE_DIR="${HOME}/.cache/hares"
uv run --no-sync python scripts/nzertf_measured_baseline.py \
    --output /tmp/nzertf-measured-baseline.json
```

20-probe indoor air temperature RMSE (C):

| Study year | Profile | Sensor-clean | Anomaly-excluded |
|------------|---------|--------------|------------------|
| 1 | accurate | 0.950180 | 0.960776 |
| 1 | fast | 0.930465 | 0.939933 |
| 2 | accurate | 1.139977 | 1.150420 |
| 2 | fast | 1.109750 | 1.117796 |

Whole-home daily CV(RMSE) / NMBE (%) and sub-meter daily CV(RMSE) (%),
sensor-clean mask:

| Year | Profile | Gross elec CV/NMBE | Net elec CV/NMBE | Base | DHW | HVAC | PV |
|------|---------|--------------------|------------------|------|-----|------|----|
| 1 | accurate | 31.70 / 24.99 | 1176.39 / 635.44 | 11.91 | 51.67 | 63.47 | 27.00 |
| 1 | fast | 29.94 / 23.39 | 1142.30 / 593.95 | 11.91 | 51.79 | 59.91 | 27.00 |
| 2 | accurate | 22.71 / 17.52 | 314.01 / 111.12 | 15.26 | 45.86 | 44.08 | 28.55 |
| 2 | fast | 21.62 / 16.43 | 305.53 / 102.43 | 15.26 | 45.69 | 41.94 | 28.55 |

Whole-home daily CV(RMSE) / NMBE (%) and sub-meter daily CV(RMSE) (%),
anomaly-excluded mask:

| Year | Profile | Gross elec CV/NMBE | Net elec CV/NMBE | Base | DHW | HVAC | PV |
|------|---------|--------------------|------------------|------|-----|------|----|
| 1 | accurate | 31.63 / 24.60 | 890.48 / 466.91 | 12.11 | 51.71 | 64.31 | 27.41 |
| 1 | fast | 29.86 / 23.00 | 865.22 / 436.23 | 12.11 | 51.85 | 60.72 | 27.41 |
| 2 | accurate | 22.49 / 17.19 | 179.51 / 55.66 | 15.50 | 48.76 | 45.16 | 23.50 |
| 2 | fast | 21.48 / 16.20 | 174.66 / 50.29 | 15.50 | 48.57 | 43.11 | 23.50 |

The envelope also records hourly and 15-minute NMBE/CV(RMSE) and daily NMBE
for every whole-home and sub-meter channel, plus the indoor-temperature
channel's 20-probe RMSE and CV(RMSE)/NMBE for both masks.

The baseline tables above reflect the clean-base measurement below; the
Corpus B fixture correction changed the reported `pv` and `net_elec` series
and left the observed values, probe aggregates, DHW splits, masks, and
backfill counts unchanged at recorded precision.

##### Fixture boundaries and disclosures

Both canonical fixtures represent NIST's SunPower SPR-320E-WHT-U array as one
aggregate 10,240 W DC `PVSystem` and one `Inverter` with `MaxPowerOutput`
`10000` W and `InverterEfficiency` `0.955`. NIST's physical topology is two
5 kW inverters for 10,000 W AC at 0.955 weighted efficiency. HARES PVWatts
scaling makes two balanced 5,120 W DC / 5,000 W AC systems and the single
aggregate 10,240 W DC / 10,000 W AC system identical in aggregate under
uniform plane-of-array irradiance, and no NIST crosswalk channel resolves
per-inverter output.

The fixture headers and the `pv_module_thermal_boundary` record in
`calibration.real_homes.UNSUPPORTED_PHYSICS` disclose the module thermal
boundary: HARES resolves the Standard coefficient `-0.0047/C` and RoofMounted
NOCT `49 C`, while the available WHT-D datasheet gives `-0.38%/K` and NOCT
`45 C` and the exact WHT-U datasheet is unavailable, so no explicit module
thermal override is declared.

Both fixtures place all supply and return ducts in conditioned space (`living
space`, `FractionDuctArea` `1.0`), matching NIST's conditioned-space design
and the NZERTF commissioning record. The declared `0.06` supply and `0.04`
return to-outside leakage fractions are retained as unverified declarations:
NIST's commissioning target is total duct leakage below 5 percent of rated
airflow at 25 Pa, no primary NIST source publishes this per-side to-outside
split, and HARES resolves conditioned-space ducts to unity distribution
efficiency with zero modeled leakage, so the declarations do not enter the
simulated heat balance. The `duct_leakage_representation` record in
`calibration.real_homes.UNSUPPORTED_PHYSICS` carries the same disclosure.

Fixture headers ground configuration in NIST TN 1817, TN 1847, TN 1854, TN
1767, SP 1166, SP 1182, TN 1918, Healy et al. (2017), and Fanney et al.
(2017), and retain TN 2101 only as a supporting side-by-side heat-pump
reference, not as configuration provenance. `WaterFixturesUsageMultiplier`
stays `0.9414411` and is reported, never retuned. Supported modeled mechanisms
include the aggregate PVWatts array with its explicit inverter efficiency and
nameplate, the single-zone building envelope, conditioned-space ducts, and
the HPWH-only DHW model. Year 1 dedicated dehumidification and hot-gas
reheat, the 40-minute resistance timer, solar thermal preheat and SHW pumps,
and multi-zone spatial modeling remain disclosed unmodeled mechanisms.

##### Clean-base measurement provenance

The both-year Arm 1 measurement was taken with a clean build of HARES commit
`8add5581200d918c8b3230d13dc476cff5161e84`: `dirty=false`, release profile,
`version=0.1.0`, `features=[]`, `rustc 1.99.0 (b940084d7 2026-09-28)`, and
rebuilt extension SHA-256
`fda133badfcf40381f3ce5ef13960d8474ff83668bfc416568add901a91fd802`. The
measurement-time calibration commit is
`66e74bf04e0df02fca4c9cd292c11bf8c00db64d`, landed as calibration commit
`8ea2c09799fe01d32925a8d8bcccff568dff4a22`. The harness schema, commands, and
result index live in the calibration harness document
(`docs/NZERTF_Validation_Harness.md` in the calibration checkout).

The fresh clean measurement compared all 514 numeric leaves of the NZERTF
measured baseline against the previous committed envelope: 382 leaves
unchanged, 132 leaves changed, zero structural or non-numeric deltas, and a
maximum absolute delta of `1.900821`. The changed leaves are the `pv` and
`net_elec` scores plus floating-point round-off on otherwise unchanged `base`
and `gross_elec` leaves. The committed Corpus B fixture pins, `corpus_b`
fingerprint, and envelope were recaptured explicitly after the fixture
correction rather than silently re-baselined: every other corpus fingerprint
and NIST digest is unchanged, and no pinned observed maximum or pre-registered
ceiling was widened. Fast remains provisional context for this measurement.

##### Both-year Arm 1 methodology

Arm 1 reports both study years with the same mask applied to observed and
simulated series. Each channel reports the signed same-mask energy ledger:
`observed_kwh`, `simulated_kwh`, `signed_difference_kwh`,
`signed_difference_pct_of_observed_magnitude`, `nmbe_hourly_pct`, `r2_15min`,
`rmse_hourly_kw`, `n_days`, and `n_steps`. The energy values come from the
masked energy helper and the score fields from the Arm 1 audits, so the ledger
cannot drift from the published scores.

The sign conventions are explicit:

- `signed_difference_kwh = simulated_kwh - observed_kwh`; the percentage
  divides by the observed magnitude, so a positive value means the twin is
  high on a positive-consumption channel.
- `nmbe_hourly_pct` keeps the repository's G14 convention: positive means the
  model under-predicts (observed minus simulated).
- `pv_kw` is signed with generation negative. A positive PV signed difference
  means the twin generated less than observed, and a PV NMBE is not a
  consumption error.
- `dhw_shw_pumps` is observed-only (`modeled: false`) because the twin has no
  solar-thermal model. Its simulated and difference fields are null rather
  than a fabricated zero.

Full-year simulated and raw observed totals are reported in a separate
`full_year_context` block, never compared with clean-day observations. Each
channel total sums only finite hourly samples and reports its included and
excluded step counts (`observed_full_year_n_steps_included`,
`observed_full_year_n_steps_excluded`,
`simulated_full_year_n_steps_included`,
`simulated_full_year_n_steps_excluded`). The NIST releases carry non-finite
hours, so a total with excluded steps is a finite-hour total rather than a
complete-year total. NIST published prorated values are not mixed into the
same-mask ledger. Every observed full-year context total is finite in this
measurement: Year 1 sums 8,630 finite hours for `net_elec` and `gross_elec`,
8,631 for `hvac`, 8,671 for `base`, `pv`, and `vent`, and 8,672 for the DHW
channels (88 to 130 excluded hours); Year 2 sums 8,671 finite hours for
`net_elec`, `gross_elec`, and `hvac` and 8,673 for the remaining observed
channels (87 to 89 excluded hours). Simulated full-year totals cover all 8,760
hours, and the unmodeled `dhw_shw_pumps` row reports null simulated totals and
counts. These totals are context only and are never compared with clean-day
observations.

##### Masks, backfill, and exclusions

`sensor_clean` keeps days whose metered power channels, PV channels, and onsite
outdoor temperature are finite and inside their physical ranges for every
hour, and which contain no ERA5-temperature-backfilled hour. NIST physical QC
range-gates power channels at 0 to 100,000 W, PV channels at -500 to 100,000 W,
and outdoor air temperature at -40 to 50 C; any day with an out-of-range or
non-finite hour is excluded by the day-level sensor QC flag. Onsite outdoor
temperature is used where it passes QC and ERA5 fills the gaps; every day
containing any backfilled hour is excluded, and those backfilled days are also
out of OAT range and therefore within the sensor-QC-invalid days.

`anomaly_excluded` applies the same physical QC and backfill screen and
additionally removes the cited operational anomaly windows. Those windows are
inclusive dates from the NIST NZERTF Year 1 and Year 2 data known-gaps
records, Healy et al. (2017), and Fanney et al. (2017), published through
https://pages.nist.gov/netzero/. Operational anomalies are kept separate from
per-hour channel range QC so operational changes and sensor range failures are
reported independently.

| Year | sensor_clean days | anomaly_excluded days | sensor_qc_invalid dates | OAT backfill days | operational_anomaly dates |
|---|---:|---:|---:|---:|---:|
| 1 | 349 | 327 | 16 | 9 | 27 |
| 2 | 342 | 314 | 23 | 6 | 34 |

Year 1 OAT backfill dates are `2013-08-02` to `2013-08-06`, `2013-11-03`,
`2014-01-31`, `2014-05-13`, and `2014-05-14` (104 hours). Year 2 OAT backfill
dates are `2015-10-19` to `2015-10-22`, `2016-01-25`, and `2016-01-26` (87
hours).

Cited operational anomaly windows (inclusive):

- Year 1: `2013-08-02` to `2013-08-06` (multi-day DAQ outage); `2013-08-24`
  to `2013-09-03` (solar hot-water glycol pump off); `2013-11-25` to
  `2013-12-05` (heat-pump water heater compressor wire dislodged).
- Year 2: `2015-02-19` to `2015-03-17` (solar hot-water valve mis-set, SHW
  offline); `2015-05-30` to `2015-06-01` (heat-pump outdoor relay failed);
  `2015-10-20` to `2015-10-23` (multi-day DAQ outage).

Full excluded date lists and raw file digests live in the calibration harness
document.

##### Accurate default same-mask signed energy ledger

| Year | Mask | Channel | Obs kWh | Sim kWh | Diff kWh | Diff % | NMBE % | R2 | RMSE kW | n_days/n_steps |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | sensor_clean | net_elec | -487.94 | -3579.62 | -3091.68 | -633.62 | 633.70 | 0.748 | 1.381 | 349/8376 |
| 1 | sensor_clean | gross_elec | 12635.66 | 9487.09 | -3148.57 | -24.92 | 24.92 | 0.160 | 1.010 | 349/8376 |
| 1 | sensor_clean | hvac | 5982.08 | 3038.12 | -2943.96 | -49.21 | 49.22 | 0.189 | 0.824 | 349/8376 |
| 1 | sensor_clean | dhw | 1388.77 | 1534.11 | 145.34 | 10.47 | -10.47 | -2.972 | 0.493 | 349/8376 |
| 1 | sensor_clean | base | 4760.96 | 4414.62 | -346.34 | -7.27 | 7.28 | 0.827 | 0.217 | 349/8376 |
| 1 | sensor_clean | pv | -13123.60 | -13066.71 | 56.89 | 0.43 | -0.43 | 0.859 | 0.930 | 349/8376 |
| 1 | sensor_clean | vent | 503.85 | 500.24 | -3.61 | -0.72 | 0.72 | -0.172 | 0.006 | 349/8376 |
| 1 | sensor_clean | dhw_hpwh | 1078.78 | 1534.11 | 455.34 | 42.21 | -42.21 | -3.017 | 0.490 | 349/8376 |
| 1 | sensor_clean | dhw_shw_pumps | 309.99 | n/a | n/a | n/a | n/a | n/a | n/a | 349/8376 |
| 1 | anomaly_excluded | net_elec | -610.89 | -3454.50 | -2843.60 | -465.48 | 465.54 | 0.745 | 1.393 | 327/7848 |
| 1 | anomaly_excluded | gross_elec | 11740.14 | 8860.82 | -2879.31 | -24.53 | 24.53 | 0.169 | 1.009 | 327/7848 |
| 1 | anomaly_excluded | hvac | 5558.64 | 2806.18 | -2752.46 | -49.52 | 49.52 | 0.204 | 0.830 | 327/7848 |
| 1 | anomaly_excluded | dhw | 1240.50 | 1446.89 | 206.39 | 16.64 | -16.64 | -3.764 | 0.485 | 327/7848 |
| 1 | anomaly_excluded | base | 4468.77 | 4139.18 | -329.59 | -7.38 | 7.38 | 0.826 | 0.218 | 327/7848 |
| 1 | anomaly_excluded | pv | -12351.03 | -12315.32 | 35.71 | 0.29 | -0.29 | 0.855 | 0.947 | 327/7848 |
| 1 | anomaly_excluded | vent | 472.24 | 468.57 | -3.66 | -0.78 | 0.78 | -0.175 | 0.006 | 327/7848 |
| 1 | anomaly_excluded | dhw_hpwh | 948.67 | 1446.89 | 498.21 | 52.52 | -52.52 | -3.870 | 0.483 | 327/7848 |
| 1 | anomaly_excluded | dhw_shw_pumps | 291.82 | n/a | n/a | n/a | n/a | n/a | n/a | 327/7848 |
| 2 | sensor_clean | net_elec | -1428.68 | -3011.63 | -1582.95 | -110.80 | 110.81 | 0.780 | 1.188 | 342/8208 |
| 2 | sensor_clean | gross_elec | 11409.67 | 9416.58 | -1993.09 | -17.47 | 17.47 | 0.263 | 0.702 | 342/8208 |
| 2 | sensor_clean | hvac | 4828.50 | 3417.49 | -1411.02 | -29.22 | 29.23 | 0.361 | 0.422 | 342/8208 |
| 2 | sensor_clean | dhw | 1350.93 | 1395.44 | 44.52 | 3.30 | -3.30 | -3.200 | 0.457 | 342/8208 |
| 2 | sensor_clean | base | 4843.02 | 4252.55 | -590.47 | -12.19 | 12.19 | 0.821 | 0.217 | 342/8208 |
| 2 | sensor_clean | pv | -12838.34 | -12428.21 | 410.14 | 3.19 | -3.20 | 0.853 | 0.947 | 342/8208 |
| 2 | sensor_clean | vent | 387.22 | 351.10 | -36.12 | -9.33 | 9.33 | -2.003 | 0.006 | 342/8208 |
| 2 | sensor_clean | dhw_hpwh | 1041.14 | 1395.44 | 354.30 | 34.03 | -34.03 | -3.233 | 0.453 | 342/8208 |
| 2 | sensor_clean | dhw_shw_pumps | 309.79 | n/a | n/a | n/a | n/a | n/a | n/a | 342/8208 |
| 2 | anomaly_excluded | net_elec | -1879.88 | -2922.80 | -1042.93 | -55.48 | 55.49 | 0.819 | 1.062 | 314/7536 |
| 2 | anomaly_excluded | gross_elec | 10113.82 | 8380.45 | -1733.37 | -17.14 | 17.14 | 0.265 | 0.677 | 314/7536 |
| 2 | anomaly_excluded | hvac | 4143.23 | 2928.93 | -1214.30 | -29.31 | 29.31 | 0.320 | 0.406 | 314/7536 |
| 2 | anomaly_excluded | dhw | 1179.63 | 1236.84 | 57.21 | 4.85 | -4.85 | -3.378 | 0.447 | 314/7536 |
| 2 | anomaly_excluded | base | 4437.36 | 3891.72 | -545.64 | -12.30 | 12.30 | 0.827 | 0.213 | 314/7536 |
| 2 | anomaly_excluded | pv | -11993.69 | -11303.25 | 690.44 | 5.76 | -5.76 | 0.882 | 0.849 | 314/7536 |
| 2 | anomaly_excluded | vent | 353.59 | 322.95 | -30.64 | -8.66 | 8.67 | -1.717 | 0.005 | 314/7536 |
| 2 | anomaly_excluded | dhw_hpwh | 896.15 | 1236.84 | 340.69 | 38.02 | -38.02 | -3.429 | 0.444 | 314/7536 |
| 2 | anomaly_excluded | dhw_shw_pumps | 283.48 | n/a | n/a | n/a | n/a | n/a | n/a | 314/7536 |

The fast profile is provisional context only, remains provisional and
unadvertised, and is not accepted validation evidence; its both-year ledger
and probe tables are reported in the calibration harness document.

##### Probe aggregates

The five aggregates are reported under `probe_aggregates.groups` with their
actual membership list, probe count, role, and per-mask statistics. Membership
is pinned from the NIST `Metadata-hour.csv` `Measurement_Location` labels and
guarded in `calibration/nzertf.py`. A renamed, added, removed, or reclassified
probe fails closed with a schema error naming the missing and unexpected
probes, and a metadata table without the `Measurement_Location` column fails
closed with the same schema error.

- Above-grade non-attic (16, primary comparable aggregate):
  `IndEnv_RoomTempBA1Temp`, `IndEnv_RoomTempBA2Temp`,
  `IndEnv_RoomTempBR2Temp`, `IndEnv_RoomTempBR3Temp`,
  `IndEnv_RoomTempBR4Temp`, `IndEnv_RoomTempDRTemp`,
  `IndEnv_RoomTempHallLowerMid`, `IndEnv_RoomTempHallLowest`,
  `IndEnv_RoomTempHallMiddle`, `IndEnv_RoomTempHallUpper`,
  `IndEnv_RoomTempHallUpperMid`, `IndEnv_RoomTempKitchenTemp`,
  `IndEnv_RoomTempLRTemp`, `IndEnv_RoomTempMBATemp`,
  `IndEnv_RoomTempMBRTemp`, and `IndEnv_RoomTempWDTemp`.
- Basement (4, observed-only): `IndEnv_RoomTempBasementNE`,
  `IndEnv_RoomTempBasementNW`, `IndEnv_RoomTempBasementSE`, and
  `IndEnv_RoomTempBasementSW`.
- Attic-qualified (4, observed-only, excluded from the conditioned mean):
  `IndEnv_RoomTempAtticNE`, `IndEnv_RoomTempAtticNW`,
  `IndEnv_RoomTempAtticSE`, and `IndEnv_RoomTempAtticSW`.
- Living room (1, thermostat-location diagnostic): `IndEnv_RoomTempLRTemp`.
- Conditioned 20-probe mean: the 16 above-grade plus 4 basement probes. The
  existing `indoor_temp_c` remains this 20-probe non-attic conditioned mean,
  and `indoor_temp_living_c` remains the thermostat-room diagnostic.

Each probe is range-gated at 0 to 50 C per hour and excluded from its
aggregate when missing or out of range; the meter day is never invalidated by
a probe reading. An aggregate is NaN only when every probe in its group is
invalid at that hour. Comparable groups report
`mean_bias_c = simulated_mean_c - observed_mean_c`, plus RMSE and R2 on days
where both series are finite at every hour; basement and attic are labeled
observed-only because the twin is single-zone.

| Year | Mask | Group | n_probes | Observed mean C | Simulated mean C | Mean bias C | RMSE C |
|---|---|---|---:|---:|---:|---:|---:|
| 1 | sensor_clean | conditioned_20_probe | 20 | 21.802 | 22.607 | 0.805 | 0.950 |
| 1 | sensor_clean | living_room | 1 | 21.686 | 22.607 | 0.921 | 1.076 |
| 1 | sensor_clean | above_grade_non_attic | 16 | 22.170 | 22.607 | 0.436 | 0.767 |
| 1 | sensor_clean | basement | 4 | 20.329 | n/a | n/a | n/a |
| 1 | sensor_clean | attic | 4 | 23.112 | n/a | n/a | n/a |
| 1 | anomaly_excluded | conditioned_20_probe | 20 | 21.790 | 22.607 | 0.817 | 0.961 |
| 1 | anomaly_excluded | living_room | 1 | 21.674 | 22.607 | 0.933 | 1.085 |
| 1 | anomaly_excluded | above_grade_non_attic | 16 | 22.161 | 22.607 | 0.446 | 0.769 |
| 1 | anomaly_excluded | basement | 4 | 20.306 | n/a | n/a | n/a |
| 1 | anomaly_excluded | attic | 4 | 23.104 | n/a | n/a | n/a |
| 2 | sensor_clean | conditioned_20_probe | 20 | 21.805 | 22.811 | 1.006 | 1.140 |
| 2 | sensor_clean | living_room | 1 | 21.649 | 22.811 | 1.162 | 1.370 |
| 2 | sensor_clean | above_grade_non_attic | 16 | 22.192 | 22.811 | 0.619 | 0.817 |
| 2 | sensor_clean | basement | 4 | 20.255 | n/a | n/a | n/a |
| 2 | sensor_clean | attic | 4 | 23.365 | n/a | n/a | n/a |
| 2 | anomaly_excluded | conditioned_20_probe | 20 | 21.901 | 22.923 | 1.022 | 1.150 |
| 2 | anomaly_excluded | living_room | 1 | 21.736 | 22.923 | 1.187 | 1.390 |
| 2 | anomaly_excluded | above_grade_non_attic | 16 | 22.295 | 22.923 | 0.628 | 0.814 |
| 2 | anomaly_excluded | basement | 4 | 20.324 | n/a | n/a | n/a |
| 2 | anomaly_excluded | attic | 4 | 23.562 | n/a | n/a | n/a |

The primary comparable aggregate is above-grade non-attic: mean bias is
`+0.436 C` in Year 1 and `+0.619 C` in Year 2 on the sensor-clean mask, below
the `0.5 C` indoor target only in Year 1. The living-room diagnostic is biased
higher (`+0.921 C` in Year 1 and `+1.162 C` in Year 2), exceeding `0.5 C` in
both years, so the single-zone twin does not claim indoor-temperature closure.

##### DHW split

`dhw_split` reports, for each mask, the observed manifold hot draw, the
observed CW/DW hot draw (the clothes-washer plus dishwasher hot branches), the
derived observed fixture-only hot draw (manifold hot minus CW/DW hot), and the
modeled fixture-only and wet-appliance draws in litres. Because the NIST
manifold hot counter includes the clothes-washer and dishwasher hot branches,
the observed fixture-only draw subtracts observed CW/DW hot so the comparison
is like-for-like.

The modeled split is the engine-normalized daily fixture-only and
wet-appliance draw HARES resolves and simulates from the HPXML fixture and
canonical schedule: seven-day instrumented fixture and zero-fixture controls
read the water heater's draw-flow telemetry, convert it to litres at the
resolved hot-supply density, and map the weekday totals across the study
calendar. It does not use the raw pre-normalization event weights and does not
re-implement the HPXML draw formulas. `WaterFixturesUsageMultiplier` stays
`0.9414411` and is reported, never retuned; it encodes the published NIST TN
1817 water-fixture target. The observed channels are the NIST cumulative
daily-reset gallon counters converted to hourly litres with local-midnight
reset handling so they stay correct across DST transitions.

Daily flow totals above plausible per-day measurement bounds (160 gal manifold
hot, 20 gal clothes-washer hot, 20 gal dishwasher hot) are listed under
`dhw_split.outliers` and excluded from the diagnostic means on both masks. The
Year 1 `2013-07-01` manifold hot day is the disclosed outlier at `2025.0327`
gal; it is excluded from the means and reported separately, never fit. Days
with non-finite flow readings are listed under `excluded_missing_flow_dates`
and excluded from the same means. A day that is both missing a flow branch and
above an outlier bound is recorded as missing, so the missing-flow and outlier
exclusion counters in each mask are mutually exclusive and reconcile with
`n_days_used`.

| Year | Mask | Quantity | Total L | Mean daily L |
|---|---|---|---:|---:|
| 1 | sensor_clean | observed manifold hot | 84570.9 | 243.02 |
| 1 | sensor_clean | observed CW/DW hot | 3587.8 | 10.31 |
| 1 | sensor_clean | observed fixture-only hot | 80983.0 | 232.71 |
| 1 | sensor_clean | modeled fixture-only | 92330.3 | 265.32 |
| 1 | sensor_clean | modeled wet-appliance | 7979.7 | 22.93 |
| 1 | anomaly_excluded | observed manifold hot | 78949.9 | 242.18 |
| 1 | anomaly_excluded | observed CW/DW hot | 3383.3 | 10.38 |
| 1 | anomaly_excluded | observed fixture-only hot | 75566.7 | 231.80 |
| 1 | anomaly_excluded | modeled fixture-only | 86514.7 | 265.38 |
| 1 | anomaly_excluded | modeled wet-appliance | 7508.5 | 23.03 |
| 2 | sensor_clean | observed manifold hot | 85983.0 | 251.41 |
| 2 | sensor_clean | observed CW/DW hot | 3635.0 | 10.63 |
| 2 | sensor_clean | observed fixture-only hot | 82348.1 | 240.78 |
| 2 | sensor_clean | modeled fixture-only | 90661.8 | 265.09 |
| 2 | sensor_clean | modeled wet-appliance | 7966.0 | 23.29 |
| 2 | anomaly_excluded | observed manifold hot | 78873.1 | 251.19 |
| 2 | anomaly_excluded | observed CW/DW hot | 3309.4 | 10.54 |
| 2 | anomaly_excluded | observed fixture-only hot | 75563.8 | 240.65 |
| 2 | anomaly_excluded | modeled fixture-only | 83298.6 | 265.28 |
| 2 | anomaly_excluded | modeled wet-appliance | 7282.6 | 23.19 |

Modeled fixture-only mean `265.32` / `265.09 L/day` sits beside observed
fixture-only `232.71` / `240.78 L/day`; modeled wet-appliance mean `22.93` /
`23.29 L/day` is about 2.2 times the observed CW/DW hot mean `10.31` / `10.63
L/day`, kept as a disclosed diagnostic boundary rather than retuned. The Year
2 standalone dehumidifier remains unchanged in this measurement.

##### Component identities and residuals

Component identities hold in the ledger: observed and simulated
`gross_elec + pv - net_elec` close to floating-point round-off in both masks
and both years. Clean-mask observed anchors match the canonical record: Year 1
`hvac` 5982.08 kWh, Year 2 `hvac` 4828.50 kWh, Year 1 `pv` -13123.60 kWh, and
Year 2 `pv` -12838.34 kWh.

Visible residuals include Year 1 HVAC low by about 2944 kWh on the clean mask
because dedicated dehumidification and hot-gas reheat plus the 40-minute
resistance timer are unmodeled; DHW high by `10.47 %` in Year 1 and `3.30 %`
in Year 2 on the clean mask because the HPWH-only twin omits solar thermal
and its pumps; and PV slightly low generation in both years (signed differences
`+56.89` kWh in Year 1 and `+410.14` kWh in Year 2, `0.43 %` and `3.19 %` of
observed generation, not consumption errors). The twin is single-zone, so the
basement and attic probes stay observed-only and the living-room diagnostic is
not a zone-level closure claim.

##### Reproduction

Set `HARES_WORKTREE` to a clean `8add55812` HARES worktree with its release
extension built, and set `HARES_CACHE_DIR` to the cache root (defaulting to
`${XDG_CACHE_HOME:-$HOME/.cache}/hares`). Provision the cached NIST inputs for
offline use with `uv run python tools/provision_data.py --nzertf`, then run the
canonical accurate Arm 1 command from the calibration checkout:

```bash
export HARES_WORKTREE=/path/to/clean-8add55812-HARES
export HARES_CACHE_DIR="${HARES_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/hares}"
HARES_REPO="$HARES_WORKTREE" PYTHONPATH="$HARES_WORKTREE/python" \
  uv run python -m calibration.real_homes --arm1-only --physics-profile accurate \
  --cache-dir "$HARES_CACHE_DIR/real_homes" \
  --out results/real_homes/nzertf_validation_clean_8add55812.json
```

The calibration harness document holds the harness schema, provenance, fast
provisional tables, and reproduction context; the baseline adapter invocation
above remains the canonical way to reproduce the committed profile-keyed
baseline values.

##### Sources

The cited operational anomaly windows come from the NIST NZERTF Year 1 and
Year 2 data known-gaps records, Healy et al. (2017), and Fanney et al. (2017),
published through https://pages.nist.gov/netzero/; the fixture schedule and
water-fixture baseline follow NIST TN 1817 (Omar and Bushby, 2013). Fixture
configuration sources are grounded in NIST TN 1817, TN 1847, TN 1854, TN 1767,
SP 1166, SP 1182, TN 1918, Healy et al. (2017), and Fanney et al. (2017); TN
2101 is retained only as a supporting side-by-side heat-pump reference, not as
configuration provenance.

#### Corpus C: 42-home ResStock Tier 1B

| Metric | Pre-registered ceiling | Observed | Verdict |
|--------|------------------------|----------|---------|
| Per-home delivered-energy median | `<= 0.10` | `0.071501` | pass |
| Per-home delivered-energy nearest-rank p95 | `<= 0.25` | `0.128666` | pass |
| Per-home site-energy median | `<= 0.05` | `0.037730` | pass |
| Pooled indoor-temperature RMSE | `<= 1.0 C` | `0.175076 C` | pass |

The per-home indoor-temperature RMSE p95 is `0.271823 C`, and the envelope
carries the full 42-home per-home distribution, hourly load MBE/RMSE
diagnostics, and site/delivered energy totals. Those per-home hourly
diagnostics remain non-blocking.

#### Non-blocking Corpus A/B diagnostics

The declared envelope carries per-fixture non-blocking diagnostics for all
12 Corpus A/B fixtures. Monthly NMBE/CV(RMSE) are at GL14 monthly scale and
use the common `n - 1` denominator; peak power comes from each report's meter
columns, while comfort/unmet hours and component loads come from each run's
recorded metrics. Values below are rounded to three decimal places; the
envelope holds the exact recorded values.

| Fixture | Months | Monthly NMBE (%) | Monthly CV(RMSE) (%) |
|---------|--------|------------------|----------------------|
| `195` | 12 | n/a | n/a |
| `395` | 12 | n/a | n/a |
| `600` | 12 | 0.000 | 0.000 |
| `600ff` | 12 | 0.000 | 0.000 |
| `640` | 12 | 0.000 | 0.000 |
| `650` | 12 | 0.000 | 0.000 |
| `900` | 12 | 0.000 | 0.000 |
| `900ff` | 12 | 0.000 | 0.000 |
| `920` | 12 | 0.000 | 0.000 |
| `950` | 12 | 0.000 | 0.000 |
| `nzertf_year1` | 12 | -2.110 | 2.357 |
| `nzertf_year2` | 12 | -1.553 | 1.828 |

Peak electric power and comfort/unmet hours:

| Fixture | Peak power accurate (kW) | Peak power fast (kW) | Comfort hours accurate | Comfort hours fast | Unmet load hours accurate | Unmet load hours fast |
|---------|--------------------------|----------------------|------------------------|--------------------|---------------------------|-----------------------|
| `195` | 0.000 | 0.000 | 1578.0 | 4788.0 | 7182.0 | 3972.0 |
| `395` | 0.000 | 0.000 | 6435.0 | 7295.0 | 2325.0 | 1465.0 |
| `600` | 0.200 | 0.200 | 4935.0 | 7003.0 | 3825.0 | 1757.0 |
| `600ff` | 0.200 | 0.200 | n/a | n/a | n/a | n/a |
| `640` | 0.200 | 0.200 | 5185.5 | 7364.75 | 3574.5 | 1395.25 |
| `650` | 0.200 | 0.200 | 2234.0 | 3212.0 | 1781.0 | 803.0 |
| `900` | 0.200 | 0.200 | 6309.0 | 7395.0 | 2451.0 | 1365.0 |
| `900ff` | 0.200 | 0.200 | n/a | n/a | n/a | n/a |
| `920` | 0.200 | 0.200 | 5455.0 | 7029.0 | 3305.0 | 1731.0 |
| `950` | 0.200 | 0.200 | 3427.0 | 3722.0 | 588.0 | 293.0 |
| `nzertf_year1` | 8.054 | 8.253 | 8019.0 | 7985.0 | 741.0 | 775.0 |
| `nzertf_year2` | 8.065 | 8.249 | 8086.0 | 8126.0 | 674.0 | 634.0 |

The BESTEST reports carry present electric and gas meter columns, so gross
site energy comes from those columns rather than the synthetic IdealHVAC
fallback. Their meters record the fixtures' non-HVAC electric loads: zero for
195 and 395, and the 200 W internal gains for the other cases. The free-float
fixtures carry no conditioned comfort or unmet-load metrics.

Component loads (accurate, kWh):

| Fixture | Win solar | Win cond | Opaque | Int LWR | Infil | Vent | HVAC heat | HVAC cool | Int gains | Duct loss | Int mass |
|---------|---|---|---|---|---|---|---|---|---|---|---|
| `195` | 0.000 | 0.000 | -3469.187 | 0.000 | 0.000 | 0.000 | 4069.213 | 600.081 | 0.000 | 0.000 | 0.000 |
| `395` | 0.000 | 0.000 | -4626.672 | 0.000 | 0.000 | 0.000 | 4637.335 | 10.730 | 0.000 | 0.000 | 0.000 |
| `600` | 9716.488 | -3056.539 | 3274.084 | 0.000 | -2031.539 | 0.000 | 4434.272 | 5940.353 | 1752.000 | 0.000 | 0.000 |
| `600ff` | 9716.488 | -3241.834 | 2064.804 | 0.000 | -2244.564 | 0.000 | 0.000 | 0.000 | 1752.000 | 0.000 | 0.000 |
| `640` | 9752.513 | -2552.457 | 4246.282 | 0.000 | -1702.724 | 0.000 | 2676.354 | 5706.377 | 1752.000 | 0.000 | 0.000 |
| `650` | 9716.488 | -955.339 | 7011.691 | 0.000 | -599.879 | -2479.972 | 0.000 | 4858.870 | 1752.000 | 0.000 | 0.000 |
| `900` | 9716.488 | -3274.776 | 2609.458 | 0.000 | -2173.529 | 0.000 | 1768.077 | 2439.532 | 1752.000 | 0.000 | 0.000 |
| `900ff` | 9716.488 | -3407.249 | 2106.041 | 0.000 | -2289.294 | 0.000 | 0.000 | 0.000 | 1752.000 | 0.000 | 0.000 |
| `920` | 7510.450 | -3094.524 | 1380.264 | 0.000 | -2043.684 | 0.000 | 3411.801 | 2793.316 | 1752.000 | 0.000 | 0.000 |
| `950` | 9716.488 | -996.012 | 7467.187 | 0.000 | -564.099 | -7234.387 | 0.000 | 696.616 | 1752.000 | 0.000 | 0.000 |
| `nzertf_year1` | 4293.316 | -3349.842 | -2408.028 | 0.000 | -1528.823 | -1306.658 | 5166.300 | 3940.706 | 5487.497 | 0.000 | 481.396 |
| `nzertf_year2` | 4202.565 | -2994.906 | -1387.785 | 0.000 | -1340.368 | -958.179 | 3958.455 | 5160.591 | 5374.672 | 0.000 | 464.925 |

Component loads (fast, kWh):

| Fixture | Win solar | Win cond | Opaque | Int LWR | Infil | Vent | HVAC heat | HVAC cool | Int gains | Duct loss | Int mass |
|---------|---|---|---|---|---|---|---|---|---|---|---|
| `195` | 0.000 | 0.000 | -2084.182 | 0.000 | 0.000 | 0.000 | 4406.890 | 717.629 | 0.000 | 0.000 | 0.000 |
| `395` | 0.000 | 0.000 | -2754.962 | 0.000 | 0.000 | 0.000 | 4960.194 | 14.605 | 0.000 | 0.000 | 0.000 |
| `600` | 9716.488 | -3301.977 | 4837.239 | 0.000 | -2037.681 | 0.000 | 4690.368 | 5997.492 | 1752.000 | 0.000 | 0.000 |
| `600ff` | 9716.488 | -3801.050 | 2631.692 | 0.000 | -2244.837 | 0.000 | 0.000 | 0.000 | 1752.000 | 0.000 | 0.000 |
| `640` | 9752.513 | -2780.486 | 5314.356 | 0.000 | -1711.528 | 0.000 | 2858.657 | 5757.842 | 1752.000 | 0.000 | 0.000 |
| `650` | 9716.488 | -1000.337 | 7206.244 | 0.000 | -604.709 | -2659.074 | 0.000 | 4872.323 | 1752.000 | 0.000 | 0.000 |
| `900` | 9716.488 | -3533.968 | 2675.391 | 0.000 | -2173.075 | 0.000 | 1922.952 | 2566.476 | 1752.000 | 0.000 | 0.000 |
| `900ff` | 9716.488 | -3778.695 | 2321.388 | 0.000 | -2274.925 | 0.000 | 0.000 | 0.000 | 1752.000 | 0.000 | 0.000 |
| `920` | 7510.450 | -3315.197 | 1653.910 | 0.000 | -2045.532 | 0.000 | 3680.512 | 2948.000 | 1752.000 | 0.000 | 0.000 |
| `950` | 9716.488 | -916.685 | 7445.514 | 0.000 | -563.729 | -7280.335 | 0.000 | 807.305 | 1752.000 | 0.000 | 0.000 |
| `nzertf_year1` | 4293.316 | -3529.150 | -1589.525 | 0.000 | -1526.882 | -1305.614 | 5507.602 | 4132.502 | 5487.497 | 0.000 | 476.909 |
| `nzertf_year2` | 4202.565 | -3157.179 | -1082.897 | 0.000 | -1336.141 | -955.855 | 4246.189 | 5356.126 | 5374.672 | 0.000 | 461.038 |

### Live timestep convergence suites

Every applicable Fast failure on these three suites blocks public Fast
acceptance; Accurate vectors and thresholds do not change.

| Suite | Vector/reference | Fast gate |
|-------|------------------|-----------|
| Routine free-float BESTEST fortnights (`600FF`, `900FF`) | `3600 -> 900 -> 300 -> 60 s`, reference `60 s` | Existing 5% `assert_converges` bound on peak/min/mean with finite and non-vacuity checks |
| Routine conditioned BESTEST fortnights and annual BESTEST provenance | `3600 -> 900 -> 300 s`, reference `300 s` | Existing 5% bound and `min_fine_abs = 1.0 kWh`; annual cases run in the annual validation gate |
| Routine conditioned ResStock 72-hour winter/summer coarse-load checks | `3600 s` versus `300 s` held weather, reference `300 s` | Existing 2% `assert_load_drift_within` bound and `fine.abs() > 1.0 kWh` |

The profile validation test suite (`tests/profile_validation.rs` with
`corpus.rs`, `metrics.rs`, and `envelope.rs`), declared envelope
`tests/fixtures/profile-validation/fast-envelope.json`, short-window Fast
zero-ULP pins (`tests/bestest/fast_pins.rs`), three committed Fast golden
manifests (`fast_profile_dwelling_900s`, `fast_profile_fleet_300s`,
`fast_profile_resstock_hourly`), and dedicated CI job
`physics-profile-validation` are in the repository. The CI job runs the metric
unit tests, committed-envelope integrity checks, and short paired
Accurate-vs-Fast integration and invariant runs on pull requests; the full
annual paired A/B/C corpus gate is explicitly ignored and runs as the
release/manual gate. The ordinary golden job compares all fifteen committed
manifests bitwise identical under `frame_golden compare-all`: fourteen in the
default lane and `full_year_900s_dst` in the `-F dst` lane.

The release/manual gate compares the measured candidate against the committed
pinned envelope `tests/fixtures/profile-validation/fast-envelope.json` by
default, so a regression fails even when no output path is requested. The
environment contract is:

- `HARES_CALIBRATION_SYSTEM`: required sibling calibration checkout root;
  `HARES_CACHE_DIR` or `$HOME/.cache/hares` supplies the frozen cache root.
- `HARES_NZERTF_MEASURED_JSON`: JSON written by the NZERTF adapter and
  attached to the measured candidate. The default committed pinned envelope
  carries the measured baseline, so a full gate run requires this variable;
  a candidate without it fails pinned verification.
- `HARES_PROFILE_ENVELOPE_PINNED`: pinned envelope to compare against
  (defaults to `tests/fixtures/profile-validation/fast-envelope.json`).
- `HARES_PROFILE_ENVELOPE_OUT`: optional path to write the candidate envelope
  only after the pinned comparison passes.

The pinned comparison and the pre-registered ceiling verdict stay separate:
the candidate must not exceed the pinned observed maxima or move a corpus
fingerprint, and its own `pre_registered_ceilings_verdict` still records any
ceiling failures honestly. Host frozen-corpus discovery compares the
discovered corpus fingerprints with the committed envelope as well. Run:

```bash
export HARES_CALIBRATION_SYSTEM=/path/to/HARES_CALIBRATION_SYSTEM
export HARES_CACHE_DIR="${HOME}/.cache/hares"
export HARES_NZERTF_MEASURED_JSON=/tmp/nzertf-measured-baseline.json
cargo test --release -p hares-core --test profile_validation \
    annual_paired_abc_validation_gate -- --exact --ignored --nocapture
```

The ignored Fast annual BESTEST convergence sweep is run separately with:

```bash
cargo test --release -p hares-core --test bestest \
    timestep_sweep::annual_bestest_energy_and_peak_temperature_converge_over_the_sweep \
    -- --exact --ignored --nocapture
```

All routine Fast timestep convergence suites passed with the unchanged bounds:
the free-float `600FF`/`900FF` `3600 -> 900 -> 300 -> 60 s` checks, the
conditioned `3600 -> 900 -> 300 s` checks, and the ResStock 72-hour winter and
summer `3600 s` versus `300 s` load checks. The four short-window 14-day Fast
pins also pass. The release-mode annual Fast BESTEST provenance sweep passed
inside the unchanged 5 percent bound:

| Case | Channel or metric | 3600 s | 900 s | 300 s | Max deviation from 300 s |
|------|-------------------|--------|-------|-------|--------------------------|
| 600 | heating (kWh) | 4690.368336 | 4692.376620 | 4703.735177 | 13.366841 kWh |
| 600 | cooling (kWh) | 5997.492378 | 6030.894009 | 6058.690542 | 61.198164 kWh |
| 900 | heating (kWh) | 1922.952299 | 1898.249553 | 1896.019507 | 26.932792 kWh |
| 900 | cooling (kWh) | 2566.476387 | 2563.545336 | 2572.635386 | 9.090049 kWh |
| 650 | cooling (kWh) | 4872.322692 | 4860.674871 | 4874.976353 | 14.301482 kWh |
| 950 | cooling (kWh) | 807.304691 | 800.332288 | 801.507112 | 5.797580 kWh |
| 600FF | peak temperature (C) | 66.497927 | 66.285466 | 66.231689 | 0.266238 C |
| 900FF | peak temperature (C) | 44.618710 | 44.433884 | 44.401849 | 0.216861 C |

Measured ceilings are never widened after measurement, and the existing
Accurate bands, tolerances, golden fixtures, and benchmark gate remain
unchanged.

### Paired release performance and resource measurements

These measurements compare the two physics profiles on identical inputs in
fresh child processes, with even rounds running Fast then Accurate and odd
rounds running Accurate then Fast. The campaign ran three paired alternating
rounds per workload with no reruns to chase a number. Wall time for
the existing benchmark binaries is Criterion's median point estimate; wall
time for the profiles harness is the child's own simulation runtime: stepping
for one dwelling and `Fleet::simulate` for fleets. Peak RSS
is the fresh child's `wait4` `ru_maxrss` (Linux KiB reported as MiB), with
the child also recording `/proc/self/status` `VmHWM`. Ratios are Fast divided
by Accurate, so a value below 1.00 is better for Fast. Spread is MAD and IQR
over the three per-round ratios. No wall-clock performance assertions exist
in unit or integration tests; `tests/python/test_bench_physics_profiles.py`
covers pure math, parsing, profile-guard helpers, paired campaign composition
with injected command execution, and cross-process child protocol contracts,
while the shared benchmark process tests cover cancellation and cleanup.

Host and build metadata:

| Item | Value |
|------|-------|
| Engine commit | `d2e32044671f74878b02dd7c0d2fa1cd87f839b9` with the local measurement harness changes |
| Rust toolchain | `rustc 1.99.0 (b940084d7 2026-09-28)` |
| Build profile | release for `profile_sim`; Criterion binaries use the bench profile (inherits release, codegen-units 16); allocation census build with `profiling`; no extra runtime features |
| CPU model | AMD Ryzen 9 9950X3D 16-Core Processor |
| Cores | 28 logical, 14 physical |
| Host load average before | 6.94 14.83 18.67 |
| Host load average after | 13.19 10.76 12.70 |
| Kernel | 6.18.58.1-microsoft-standard-WSL2 x86_64 |
| RSS method | fresh child `wait4` `ru_maxrss` (Linux KiB reported as MiB) plus child `/proc/self/status` `VmHWM` |
| Measurement date | 2026-12-31 |

The runner's `metadata` command and campaign record now include `git_dirty`
alongside `git_sha`, and the campaign and `metadata` commands accept
`--build-features` (default empty) to record the measured build's extra Cargo
features; the `metadata` command also renders the deterministic key/value
summary to stderr, and the campaign resolves its corpus roots from
`--calibration-root`/`--cache-root` or the established
`HARES_CALIBRATION_SYSTEM`/`HARES_CACHE_DIR` environment variables (with
`$HOME/.cache/hares` as the cache fallback) rather than a personal path.

Existing profile-explicit Criterion benchmarks (three paired rounds):

| Workload | Fast/Accurate wall ratio | Wall MAD | Wall IQR | Fast/Accurate RSS ratio | RSS MAD | RSS IQR | Fast / Accurate wall median | Fast / Accurate RSS median (MiB) |
|---|---:|---:|---:|---:|---:|---:|---|---|
| `single_building/30_day` | 0.6662 | 0.0237 | 0.0485 | 1.0461 | 0.0290 | 0.0914 | 541.925 / 843.942 ms | 44.21 / 44.07 |
| `single_building/1_year` | 0.6209 | 0.0198 | 0.0223 | 0.9865 | 0.0069 | 0.0131 | 6.243 / 10.201 s | 71.78 / 72.76 |
| `fleet_fold/chunk_64/100` | 0.6394 | 0.0010 | 0.1345 | 1.0366 | 0.0059 | 0.0401 | 51.284 / 78.423 ms | 70.71 / 68.21 |
| `fleet_fold/chunk_64/1000` | 0.6184 | 0.0036 | 0.0109 | 0.9687 | 0.0078 | 0.0355 | 469.111 / 754.183 ms | 63.76 / 65.71 |
| `rl_step/dwelling_step_single` | 0.4719 | 0.0054 | 0.0258 | 1.0033 | 0.0270 | 0.0448 | 3.572 / 7.466 us | 39.79 / 39.66 |
| `rl_episode/reset/from_toml_config` | 0.7141 | 0.0438 | 0.0683 | 0.9479 | 0.0001 | 0.0130 | 43.701 / 61.079 ms | 38.46 / 40.55 |
| `rl_episode/episode_single/96_steps` | 0.6825 | 0.0104 | 0.0237 | 1.0252 | 0.0135 | 0.0282 | 4.868 / 7.348 ms | 39.87 / 38.89 |
| `rl_episode/episode_single/8760_steps` | 0.7036 | 0.0222 | 0.0789 | 1.0061 | 0.0056 | 0.0059 | 50.104 / 74.051 ms | 43.11 / 43.11 |
| `checkpoint/save/large` | 1.0164 | 0.1089 | 0.1121 | 0.9744 | 0.0037 | 0.0907 | 47.29 / 47.53 us | 59.13 / 60.68 |
| `checkpoint/restore/large` | 0.8570 | 0.0088 | 0.0108 | 0.9830 | 0.0087 | 0.0175 | 91.39 / 108.32 us | 55.51 / 56.59 |
| `fleet_snapshot/postcard_snapshot/100` | 0.9206 | 0.0042 | 0.0211 | 1.0024 | 0.0360 | 0.0461 | 1.387 / 1.507 ms | 1696.89 / 1722.50 |
| `invariant_cost/on/large` | 0.5901 | 0.0019 | 0.0253 | 0.9677 | 0.0316 | 0.0665 | 1.664 / 2.819 ms | 50.78 / 52.48 |

The `invariant_cost/on/large` row above is the Fast and Accurate median
point estimates from this campaign's paired profile rounds at engine commit
`d2e32044671f74878b02dd7c0d2fa1cd87f839b9` (2026-12-31). It is a separate
measurement from the full-table-build versus declared-port-scope descriptive
medians in [`invariants-and-observability.md`](invariants-and-observability.md),
which were recorded without host or toolchain provenance; the two sets of
numbers are not directly comparable.

Single-building fresh-process runs at 30 s, 60 s, and 900 s resolutions
(30-day and 1-year horizons, ResStock 2025.1 fixture, warm-up disabled):

| Workload | Fast/Accurate wall ratio | Wall MAD | Wall IQR | Fast/Accurate RSS ratio | RSS MAD | RSS IQR | Accurate construction / runtime (s) | Fast construction / runtime (s) | Fast / Accurate RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|---|---|---|
| `single_building/30_day@30s` | 0.7475 | 0.0157 | 0.1198 | 0.9989 | 0.0011 | 0.0053 | 0.1038 / 1.1681 | 0.1053 / 0.6303 | 31.24 / 31.49 |
| `single_building/30_day@60s` | 0.7656 | 0.0025 | 0.0224 | 0.9877 | 0.0024 | 0.0088 | 0.0563 / 0.4165 | 0.0549 / 0.3183 | 28.96 / 29.29 |
| `single_building/30_day@900s` | 0.7064 | 0.0001 | 0.0002 | 0.9907 | 0.0045 | 0.0059 | 0.0245 / 0.0303 | 0.0246 / 0.0214 | 26.70 / 26.95 |
| `single_building/1_year@30s` | 0.7535 | 0.0023 | 0.0108 | 1.0044 | 0.0075 | 0.0134 | 0.0277 / 10.4059 | 0.0289 / 7.8174 | 26.82 / 26.70 |
| `single_building/1_year@60s` | 0.7434 | 0.0068 | 0.0148 | 0.9890 | 0.0017 | 0.0067 | 0.3338 / 4.6701 | 0.3342 / 3.4715 | 54.57 / 55.17 |
| `single_building/1_year@900s` | 0.7163 | 0.0010 | 0.0020 | 0.9956 | 0.0075 | 0.0100 | 0.0415 / 0.3491 | 0.0413 / 0.2499 | 27.45 / 27.75 |

Construction includes the dwelling build and any configured warm-up; runtime
is the configured horizon stepping. The fresh-process annual peak RSS is the
1-year row for each resolution, from 26.70 to 55.17 MiB across the two
profiles.

Fleet fresh-process runs at 900 s steps, 24-hour horizon, 8 worker threads,
chunk size 64, hourly Fleet report with verbosity 0:

| Workload | Fast/Accurate wall ratio | Wall MAD | Wall IQR | Fast/Accurate RSS ratio | RSS MAD | RSS IQR | Fast / Accurate wall (s) | Fast / Accurate RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|---|---|
| `fleet/10@900s` | 0.9646 | 0.0134 | 0.0139 | 0.9849 | 0.0180 | 0.0217 | 0.0277 / 0.0285 | 32.96 / 33.46 |
| `fleet/100@900s` | 0.9282 | 0.0175 | 0.0268 | 0.9856 | 0.0024 | 0.0436 | 0.0867 / 0.0934 | 42.80 / 43.55 |
| `fleet/1000@900s` | 0.9358 | 0.0050 | 0.0134 | 1.0039 | 0.0224 | 0.0234 | 0.7825 / 0.8172 | 49.52 / 50.07 |

Retained memory at a fixed live count of 100 ResStock 2025.1 dwellings:
Accurate retained 8133.64 KiB per dwelling (7.76 GiB projected per 1,000 live
homes); Fast retained 8094.88 KiB per dwelling (7.72 GiB projected per 1,000
live homes). The
process peak RSS was 799.91 MiB for Accurate and 796.08 MiB for Fast, a
Fast/Accurate ratio of 0.9952. The per-1,000-live-homes figures are a stated
projection from the fixed live count, never a fictional million-home resident
set.

Three-run steady-state allocation census over 100 steps after 4 settle steps
on the ResStock 2025.1 fixture, via the counting allocator and `profiling`
feature: both profiles measured 0 allocation calls and 0 bytes for every one
of the three runs (0.0 allocation calls per step and 0.0 bytes per step).

Checkpoint measurements on the ResStock 2025.1 fixture at 900 s steps after
96 prefix steps, 5 restore samples per round:

| Item | Accurate | Fast | Fast/Accurate ratio |
|---|---:|---:|---:|
| Serialized JSON bytes | 15416 | 15051 | 0.9763 |
| Postcard payload bytes | 6012 | 5788 | 0.9627 |
| Save + serialize median (us) | 68.33 | 63.65 | 0.9314 |
| Deserialize median (us) | 99.80 | 99.44 | 0.9963 |
| Restore median per round (us) | 41.29, 58.96, 42.82 | 30.65, 33.72, 30.92 | median 0.7221 (MAD 0.0202, IQR 0.0852) |

Real-corpus runs (annual hourly, warm-up converge max 40 days; ResStock tiers
use 8 threads, chunk size 64, hourly Fleet report and declared `local_clock`
alignment; NZERTF years run one dwelling each with typical weather year and
`America/New_York` civil time):

| Workload | Homes | Fast/Accurate wall ratio | Wall MAD | Wall IQR | Fast/Accurate RSS ratio | RSS MAD | RSS IQR | Fast / Accurate wall (s) | Fast / Accurate RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|---:|---|---|
| `nzertf_year1` | 1 | 0.1797 | 0.0060 | 0.0107 | 1.0049 | 0.0031 | 0.0046 | 0.1281 / 0.7134 | 28.93 / 28.79 |
| `nzertf_year2` | 1 | 0.1807 | 0.0063 | 0.0076 | 0.9941 | 0.0078 | 0.0101 | 0.1350 / 0.7542 | 28.87 / 28.89 |
| `resstock_tier1b` | 42 | 0.1095 | 0.0076 | 0.0105 | 0.9953 | 0.0004 | 0.0016 | 1.3793 / 12.4390 | 340.39 / 341.87 |
| `resstock_tier2` | 12 | 0.1514 | 0.0437 | 0.0548 | 0.9841 | 0.0051 | 0.0057 | 1.0205 / 4.8331 | 134.60 / 137.48 |

Engine versus Python and fleet wrapper overhead, on the same engine build. The
single-dwelling Python child asserts the resolved physics profile through the
extension's `resolved_model()` readback. The fleet Python child asserts every
home's configured profile, builds a resolved dwelling probe read back through
`resolved_model()`, and builds the fleet through `Fleet.from_buildings`, which
rejects mixed-profile fleets:

| Workload | Python wall median (s) | Rust child wall median (s) | Wrapper overhead (s) | Wrapper overhead (%) | Python / Rust RSS (MiB) |
|---|---:|---:|---:|---:|---|
| Single dwelling, 30-day 900 s | 0.02877 | 0.03032 | -0.00155 | -5.12 | 66.12 / 26.95 |
| Tier 1B fleet, 42 homes, annual hourly | 14.0160 | 12.4390 | +1.5770 | +12.68 | 382.62 / 341.87 |

The single-dwelling Python and Rust walls differ by less than run noise; the
fleet Python wrapper adds 1.577 s (12.68%) over the direct Rust child on the
42-home annual run.

Section utility formulas use `homes * simulated_years / wall_hours` for
home-years per wall-hour, `1,000,000 * CPU_seconds_per_home_year / 3600` for
CPU-hours per million home-years, and `CPU-hours / effective_cores` for
wall-hours per million home-years. Wall throughput uses the single-building
stepping-runtime and fleet/corpus `Fleet::simulate` medians above; the fleet
simulation interval includes per-home construction, configured warm-up,
stepping, and folding. CPU cost uses the median whole-child `wait4` user+system CPU
time, including construction and process overhead, rather than estimating CPU
from thread count. The 24-hour fleet rows use `1/365` simulated year and the
annual corpus rows use one simulated year. The annual ResStock corpus runs
used 8 effective worker threads, chunk size 64, warm-up converge max 40 days, an
hourly Fleet report at verbosity 0 (the reporting overhead included above),
and `Fleet` streaming folded batch simulation rather than `SteppableFleet`;
NZERTF used one thread and one dwelling.

| Workload | Homes | Threads | Fast home-years/wall-hour | Accurate home-years/wall-hour | Fast CPU-hours/million home-years | Accurate CPU-hours/million home-years | Fast wall-hours/million home-years | Accurate wall-hours/million home-years |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `corpus_c/tier1b` | 42 | 8 | 109623.1 | 12155.3 | 70.55 | 460.37 | 8.82 | 57.55 |
| `corpus_c/tier2` | 12 | 8 | 42332.3 | 8938.4 | 91.70 | 352.16 | 11.46 | 44.02 |
| `corpus_b/nzertf_year1` | 1 | 1 | 28107.4 | 5046.1 | 48.61 | 229.60 | 48.61 | 229.60 |
| `corpus_b/nzertf_year2` | 1 | 1 | 26660.8 | 4773.5 | 50.44 | 241.99 | 50.44 | 241.99 |
| `fleet/1000@900s` | 1000 | 8 | 12604.6 | 12068.8 | 467.84 | 506.40 | 58.48 | 63.30 |
| `fleet/100@900s` | 100 | 8 | 11373.8 | 10557.0 | 486.08 | 539.30 | 60.76 | 67.41 |
| `fleet/10@900s` | 10 | 8 | 3558.0 | 3464.0 | 767.31 | 818.84 | 95.91 | 102.35 |

The paired acceptance rule required Fast median wall ratio at most 1.00 and
Fast median peak-RSS ratio at most 1.00 on every affected workload. The
measured campaign does not pass that rule: 15 of 26 affected workload
comparisons pass both ratios and 11 fail. The failures are `checkpoint/save/large`
wall ratio 1.0164; and peak RSS ratios above 1.00 on
`single_building/30_day` 1.0461, `fleet_fold/chunk_64/100` 1.0366,
`rl_step/dwelling_step_single` 1.0033, `rl_episode/episode_single/96_steps`
1.0252, `rl_episode/episode_single/8760_steps` 1.0061,
`fleet_snapshot/postcard_snapshot/100` 1.0024, `single_building/1_year@30s`
1.0044, `fleet/1000@900s` 1.0039, `checkpoint` restore process 1.0014, and
`corpus_b/nzertf_year1` 1.0049. The published values are reported as measured;
no ratio, ceiling, threshold, tolerance, or pin was changed and no blind
reruns were made. Fast therefore remains provisional and unadvertised.

The informational retention-review trigger asks whether the median wall or
wall/RSS-adjusted throughput improvement on `single_building/1_year` or
`rl_step/dwelling_step_single` falls below 10%. It did not trigger:
`single_building/1_year` measured 37.91% wall and 38.75% wall/RSS-adjusted
improvement; `single_building/1_year@900s` measured 28.37% wall and 28.69%
adjusted; `rl_step/dwelling_step_single` measured 52.81% wall and 52.65%
adjusted.

Neutral controls `thermal_step` and `rc_solver` are profile-neutral (no
profile axis) and remain unchanged, with `THRESHOLD_RATIO=1.20` and
`ACCEPTED_RATIOS=()` untouched in `.github/scripts/bench-gate.sh` and its
self-test green. The external EnergyPlus wall/RSS comparison is pending:
no EnergyPlus or OpenStudio binary is installed on this host, so no
EnergyPlus parity or speed claim is made.

The measurement runner is `scripts/bench_physics_profiles.py` with pure unit
tests in `tests/python/test_bench_physics_profiles.py`; the profile-aware
child harness is `crates/hares-core/examples/profile_sim.rs`. Corpus inputs
are resolved inside their declared roots, checked against the manifest's
SHA-256 pins, and checked for agreement with its bedroom overrides. The
Criterion binaries were built with `bash .github/scripts/bench-gate.sh build-binaries
target/profile-bench`. The two `profile_sim` binaries share one example
source and were built in release mode, with the allocation census copy built
using `--features profiling` (the profiling build installs the counting
allocator, so the timing copy is built without extra features). The campaign
then ran once with three paired alternating rounds:

```bash
export HARES_CALIBRATION_SYSTEM=/path/to/HARES_CALIBRATION_SYSTEM
export HARES_CACHE_DIR="${HOME}/.cache/hares"
bash .github/scripts/bench-gate.sh build-binaries target/profile-bench
cargo build --release -p hares-core --example profile_sim --locked
cp target/release/examples/profile_sim target/release/examples/profile_sim-measure
cargo build --release -p hares-core --features profiling --example profile_sim --locked
mv target/release/examples/profile_sim target/release/examples/profile_sim-alloc
mv target/release/examples/profile_sim-measure target/release/examples/profile_sim
uv run --no-sync maturin develop --release --locked
uv run --no-sync python scripts/bench_physics_profiles.py campaign \
    --output /tmp/profile-campaign.json --rounds 3 \
    --calibration-root "$HARES_CALIBRATION_SYSTEM" \
    --cache-root "$HARES_CACHE_DIR" \
    --build-features ""
```

Root flags override the environment; when a flag is omitted the campaign uses
`HARES_CALIBRATION_SYSTEM` (required for corpus phases) and `HARES_CACHE_DIR`
(falling back to `$HOME/.cache/hares`). The NZERTF adapter requires the same
calibration/cache contract and writes its `--output` atomically.

---

## OCHRE Parity Tests

OCHRE ([Blonsky et al. 2021](https://doi.org/10.1016/j.apenergy.2021.116732),
repo at https://github.com/NREL/OCHRE) is the pinned ballpark and differential
reference for energy and power comparisons, vendored as a git submodule at
`vendors/OCHRE/`. It is not a correctness oracle for envelope physics:
EnergyPlus, ASHRAE, and BESTEST own that role. The pinned commit is recorded
in the "OCHRE Reference" section above. HARES runs side-by-side simulations
on identical inputs (same HPXML building description, weather file, and
schedules) and compares output columns.

### Whole-building parity

`tests/python/test_ochre_parity.py` runs both engines on a BEopt example
dwelling and compares aggregated energy (kWh) per output column.

Tolerances are set per column, informed by ASHRAE 140-2023 §7
acceptance ranges:

| Column | Tolerance | Rationale |
|--------|-----------|-----------|
| Total Electric Power | 10% | Tolerates unimplemented equipment differences |
| HVAC Heating Electric Power | 15% | ASHRAE 140 acceptance range for annual heating |
| HVAC Cooling Electric Power | 5% | Tighter: cooling is well-characterised |
| Ventilation Fan Electric Power | 2% | Schedule-driven, expects close match |
| MELs / TV / Refrigerator | 2% | Schedule-driven, expects close match |
| Indoor Lighting Electric Power | 5% | Schedule-driven |
| Exterior Lighting Electric Power | 10% | Higher tolerance for exterior controls |

When the OCHRE reference value is near zero (`< 1e-9`), the comparison
switches to an absolute bound rather than relative error.

### Equipment-level parity

Each equipment subsystem has its own parity test against OCHRE:

| Test file | What it validates |
|-----------|-------------------|
| `hares-equipment/tests/hvac_parity.rs` | HVAC fuel input, thermal output, COP |
| `hares-equipment/tests/water_heater_parity.rs` | Tank temperature evolution, draw timing |
| `hares-equipment/tests/der_parity.rs` | Battery, PV, EV equipment |
| `hares-input/tests/hpxml_parity.rs` | HPXML field extraction matches OCHRE parsing |
| `hares-input/tests/weather_parity.rs` | Weather ingestion, derived quantities |
| `hares-input/tests/schedule_parity.rs` | Schedule loading and time-indexing |
| `hares-physics/tests/solar_parity.rs` | Solar position, tilted irradiance |

### Envelope oracle tests

These compare HARES thermal envelope response against OCHRE for
controlled scenarios and pin the structural wiring and analytical balances:

| Test file | Scenario |
|-----------|----------|
| `tests/freefloat_oracle.rs` | No equipment: envelope response only |
| `tests/conditioned_oracle.rs` | Conditioned envelope: ideal HVAC scheduled setpoint tracking, dynamic ASHP setpoint telemetry and seasonal activation, physical attic invariants, OCHRE load ballpark checks, and diagnostic output |
| `tests/envelope_oracle.rs` | Zone temperature evolution |
| `tests/structural_envelope_oracle.rs` | Structural element validation and real HPXML roof wiring |
| `crates/hares-envelope/tests/multi_zone_coupling.rs` | Multi-zone coupling, the independent EnergyPlus/ASHRAE attic steady-state balance, and its infiltration-coupling timestep invariance |

Fixture data is stored in `tests/fixtures/` under scenario directories
(`freefloat/`, `conditioned_ideal/`, `conditioned_dynamic/`), each with
spring, summer, and winter runs at 48-72 hour durations.

---

## BESTEST (ASHRAE 140)

HARES implements ASHRAE 140-2023 standard test cases to validate the
thermal envelope solver against an internationally accepted reference.

Location: `tests/bestest/`

### Implemented cases

| Case | Description | Key metric |
|------|-------------|------------|
| 600 | Base case (high solar gain) | Annual heating and cooling loads |
| 900 | Low solar gain | Annual heating and cooling loads |
| 600FF | Free-float (no HVAC, high solar) | Peak and minimum zone temperature |
| 900FF | Free-float (no HVAC, low solar) | Peak and minimum zone temperature |
| 640 | Setback thermostat with linear morning recovery ramp | Annual heating energy |
| 650 | Night ventilation (a 1703.16 m³/h fan, 1800-0700) | Annual heating and cooling loads |
| 950 | Night ventilation, high mass | Annual heating and cooling loads |

Case 650 and Case 950 both run against their bands. The fan schedule both
cases share is the `[ventilation] flow_schedule_m3_s` fixture table, expanded
to per-step schedule values and read by the thermal solver at every step;
each distinct non-zero rate also gets a discretized model variant (the
rate's conductance inside the discretization), the coupling that reduced the
950's high-mass night purge residual. Both fixtures declare
`combination = "additive"`, so the 0.4731 m3/s fan flow adds to the 0.0180
m3/s infiltration rate (0.4911 m3/s total) as ASHRAE 140 Section 7.2.2.1.5
specifies.

### Reference bands

Each case has acceptance bounds from ASHRAE 140-2023 Informative Annex
B8: Table B8-1 (annual heating loads), Table B8-2 (annual sensible
cooling loads) and Table B8-5 (free-float temperatures). For example:

- Case 600 heating: 3,993-4,504 kWh/year
- Case 600 cooling: 5,432-6,162 kWh/year
- Case 600FF peak zone temp: 62.4-68.4 °C

The six lightweight fixtures (195, 395, 600, 600ff, 640, and 650) carry the
25 mm timber floor layer at the ASHRAE 140 Table 5-2 / 7-1 and NREL
BESTEST-GSR properties of 650 kg/m3 density and 1200 J/(kg K) specific
heat: 19,500 J/(m2 K) areal capacitance and unchanged 0.178571 m2 K/W
resistance. Their `1.003 m` underfloor insulation layer declares the
Table 5-2 footnote b minimum `0/0` density and specific heat, so the
lightweight floor resolves to three RC nodes (the timber's two diurnal
sub-layers plus the zero-capacitance insulation node floored at
`MIN_CAPACITANCE_J_K = 1,000 J/K`) and a 936,000 J/K timber full-stack
capacitance; the heavyweight fixtures keep their concrete floor mass and the
same `0/0` underfloor layer. All ten active fixtures
declare the ASHRAE 140 Section 7 conformance contract: a raised floor
exposed to outdoor air with zero underside solar and wind and `Rough`
texture, a non-leap 2023 typical year (8760 hourly steps; 35040 steps for
Case 640 at 900 s for its linear recovery ramp), and the Table A1-1 site
metadata (1650 m, 39.833 N, -104.6509 W). Current measured rows are recorded
in `docs/PHYSICS_DECISIONS.md`, and every active metric sits inside its
unchanged band. No band was widened.

These bands represent the range of results from validated simulation
engines (the report's example-results programs: BSIMAC, CSE, DeST,
EnergyPlus, ESP-r, TRNSYS). A result within the band
confirms the model is producing physically reasonable output.

Reference bands are defined in `tests/bestest/reference_bands.rs`.

### The edition contract

The bands pin the current edition, ANSI/ASHRAE 140-2023. The edition
chain: 140-2017's fabric cases were updated by Addendum a (approved
September 1, 2020; the document sometimes cited as "the 140-2017
errata" is this addendum, and no separate errata sheet exists), which
replaced the Annex B8 example results with the updated 52-case BESTEST
suite (ANL-20/26, DOI 10.2172/1643690); 140-2020 carried that suite
under the title 140-2017 Addendum b had introduced; 140-2023 renumbered the
standard editorially, moving the fabric tests from Section 5.2
(140-2017 and 140-2020) to Section 7. Per ASHRAE's own Standard 140
resource-files page, 140-2020 to 140-2023 changed folder and file
names, section numbering and headers only.

The pinned values are the current edition's Annex B8 example results:
the publicly fetchable Std140_TF_Results report (on ASHRAE's Section 7
accompanying-files page, data.ashrae.org/standard140; the full copy
hosted by the TRNSYS project has sha256
ebebff90bba76ee4971eb40e32fc0cc22a858abb311000ea833dc1dfdcde510e),
converted from the report's MWh to kWh. The standard's normative
acceptance ranges (Normative Annex A3, "Software Acceptance Criteria")
are their own pinned contract: the normative A3 mode below pins the
public addendum's ranges, curves and minimum-case rule, and the two
modes stay separate.

The suite's weather is Denver TMY3, station 725650
(`data/examples/USA_CO_Denver.epw`, "TMY3,725650" in the EPW header),
the weather file ASHRAE publishes for the Section 7 tests
(725650TY.CSV). A public validation report labels it "TMY2 Station
725650"; ASHRAE's own file list says TMY3, and the TMY3 file is what
the engine runs.

Reconciliation evidence: the engine's Case 600 cooling result
(5,940.353 kWh) sits inside the current band (5,432-6,162) while outside
the previously pinned 140-2017 band (6,137-7,964). All nine previously
pinned bands differed from the current edition's; none is shared.

### The normative A3 acceptance mode

Normative Annex A3 is the standard's own software acceptance surface,
and it runs as its own explicitly selected comparison mode beside the
B8 example bands above. Source: ANSI/ASHRAE/IBPSA Addendum a to
ANSI/ASHRAE Standard 140-2023 (approved 2025-08-29), the public
addendum PDF at
[ashrae.org](https://www.ashrae.org/file%20library/technical%20resources/standards%20and%20guidelines/standards%20addenda/140_2023_a_20250829.pdf),
sha256 `cb993847ccd4a50a10a09e27cbfc199536487490952d1438ee575e52a616e892`,
verified before transcription. The addendum revises Normative Annex A3
only; it touches neither Section 7's case definitions nor Annex B8.

The pinned contract (in `tests/bestest/a3/`):

- **Single-value ranges** (Tables A3-1 and A3-4, the addendum's
  MWh/yr converted to kWh, both bounds inclusive per A3.1): Case 600
  heating 3,750-4,980 kWh and cooling 5,000-6,830 kWh; Case 900
  heating 1,040-2,280 kWh and cooling 2,350-2,600 kWh; and the
  sensitivity rows (Case 610 - Case 600 through Case 995 - Case 985).
- **Time-series ranges** (Tables A3-2, A3-3, A3-5, A3-6): the
  February 1 and July 14 hourly zone loads compared to the
  representative curves by the Pearson correlation coefficient (curve
  shape) above 0.879 and the root mean square error (value scaling,
  kWh) below the per-case limit. The hour labels are hour-ending
  (Hour 1 is midnight to 01:00 local standard time).
- **The minimum-case rule** (Table A3-14, per A3.2): the Thermal
  Fabric Low Mass group passes when at least 30 of its 34 range cases
  are within range, the Thermal Fabric High Mass group at least 25 of
  28. A submission missing range-case results refuses: no conformance
  claim is issued from a partial run, whatever the evaluated results
  did.

The record run (`cargo test --test bestest
annex_a3_section7_group_verdicts_are_records -- --nocapture`) prints
every range case with its value and verdict. The verdicts are records,
never tuning targets: an A3 failure is a finding with numbers, and no
B8 result substitutes for an A3 one or vice versa.

The conformant Section 7 record (non-leap 2023 typical year at each fixture's
registered timestep: 8760 hourly steps, and 35040 steps for Case 640 at 900 s
for its linear recovery ramp; raised
floor, `0/0` underfloor insulation, Rough exterior textures, Table A1-1
site metadata, unified two-sided StarMesh TARP interior convection; HARES
carries annual fixtures for 600, 640, 650, 900, 920, 950, so each group's
submission is incomplete and both REFUSE conformance):

| Group | Range cases | Evaluated | Within | Disposition |
|-------|------------|-----------|--------|-------------|
| Thermal Fabric Low Mass | 34 (minimum 30) | 8 | 8 | REFUSED (26 without a result) |
| Thermal Fabric High Mass | 28 (minimum 25) | 7 | 7 | REFUSED (21 without a result) |

Every evaluated range case and every evaluated February 1 and July 14
time-series comparison is WITHIN its range. The within-range record, with
the B8 example bands beside them:

| Range case | HARES value | A3 range | B8 example band |
|------------|-------------|----------|-----------------|
| Case 600 heating | +4,434.272 kWh | [3,750, 4,980] | [3,993, 4,504] |
| Case 600 cooling | +5,940.353 kWh | [5,000, 6,830] | [5,432, 6,162] |
| Case 640 - Case 600 heating | -1,757.918 kWh | [-2,170, -1,220] | - |
| Case 640 - Case 600 cooling | -233.977 kWh | [-560, 30] | - |
| Case 650 - Case 600 cooling | -1,081.483 kWh | [-1,540, -950] | - |
| Case 900 heating | +1,768.077 kWh | [1,040, 2,280] | [1,379, 1,814] |
| Case 900 cooling | +2,439.532 kWh | [2,350, 2,600] | [2,267, 2,714] |
| Case 920 - Case 900 heating | +1,643.724 kWh | [1,510, 1,920] | - |
| Case 920 - Case 900 cooling | +353.785 kWh | [80, 480] | - |
| Case 950 - Case 900 cooling | -1,742.915 kWh | [-2,000, -1,560] | - |
| Case 600 February 1 | r 0.9994, RMSE 0.1400 kWh | r > 0.879, RMSE < 0.4194 | - |
| Case 600 July 14 | r 0.9970, RMSE 0.0797 kWh | r > 0.879, RMSE < 0.1921 | - |
| Case 640 February 1 | r 0.9965, RMSE 0.2308 kWh | r > 0.879, RMSE < 0.6559 | - |
| Case 900 February 1 | r 0.9906, RMSE 0.1014 kWh | r > 0.879, RMSE < 0.3716 | - |
| Case 900 July 14 | r 0.9905, RMSE 0.0760 kWh | r > 0.879, RMSE < 0.0967 | - |

A named limitation of the current shortwave model is the absent absorbed-zone
solar split: transmitted solar is distributed across interior surfaces by
area-weighted absorptance without a separate absorbed-zone partition, and
`crates/hares-envelope/src/thermal_solver/solar.rs` is unchanged. Case 950
annual cooling is 696.616 kWh, inside its Annex B8 band [586, 707]
(the Annex A3 Case 950 row is the Case 950 - Case 900 cooling difference); Case
900 July 14 RMSE is 0.0760 kWh (below the 0.0967 limit), with Case 900 cooling
2,439.532 kWh inside the A3 [2,350, 2,600] range. The five
heating rows are: Case 600 4,434.272 kWh (inside [3,993, 4,504]), Case 640
2,676.354 kWh energy (inside [2,403, 2,682]), Case 900 1,768.077 kWh (inside
[1,379, 1,814]), Case 920 3,411.801 kWh (inside [2,956, 3,607]), and Case
195 4,069.213 kWh (inside [3,951, 4,217]). Case 640 heating energy sits inside
its unchanged B8 band after the ASHRAE 140 Section 7.2.2.1.4 linear morning
setback recovery ramp (07:00-08:00, 10 C to 20 C, resolved at 900 s), so every
active BESTEST metric is inside its band with no band or constant tuned.

The annual 3,600/900/300 s sweep converges on the tree with the
exact-T^4 interior longwave and dynamic ISO 15099 window convection
projection: Case 600 heating 4,434.272 -> 4,432.824 -> 4,440.207 kWh and
cooling 5,940.353 -> 5,971.162 -> 5,994.438 kWh; Case 900 heating
1,768.077 -> 1,742.574 -> 1,739.977 kWh and cooling 2,439.532 -> 2,432.252
-> 2,437.815 kWh; Case 650 cooling 4,858.870 -> 4,839.471 -> 4,850.355
kWh; Case 950 cooling 696.616 -> 685.830 -> 685.028 kWh; Case 600FF peak
67.019 -> 66.310 -> 66.192 C; and Case 900FF peak 44.824 -> 44.560 ->
44.504 C, every refinement within the unchanged 5 percent bound.

**Case 900FF minimum attribution and follow-up:** the conformant Section 7
corpus moved the free-float minimum from 0.639857 to 0.427186 C through the
raised-floor boundary, underfloor `0/0` mass, Rough roof, and Table A1-1
site offsets (the 2023 non-leap 8760-step horizon moves the peak, not the
minimum). The exact-T^4 interior longwave with dynamic ISO 15099 window
interior convection projection then raises the minimum by 0.345923 K to
0.773108 C, inside [0.6, 2.2] C with 0.173108 K margin, and lowers the peak
to 44.823550 C. EnergyPlus 25.1 on the same conformant case reports a
minimum of 1.242417 C (1.25 C in the Better Building report) and a peak of
44.2922 C; the remaining gap is a named limitation of the current glazing
model (the detailed double-pane cavity and glass-absorbed shortwave warming
are not modeled), not a conformance-input effect.

The Section 7 cases without annual fixtures (610, 620, 630, 660, 670,
680, 685, 695, 910, 930, 940, 960, 980, 985, 995) are the named open
surface: adding them is the path to a complete submission, and the
refusal pins stay honest until then.

### Section 7 conformance contract

The ten active fixtures (`tests/bestest/conformance.rs` and
`tests/bestest/material_check.rs`) pin the Section 7 contract at the
assembled solver boundary: the full non-leap 2023 typical year (31,536,000 s)
at each fixture's registered timestep (8760 hourly steps; 35040 steps for
Case 640 at 900 s); raised-floor `Outdoor` boundary with zero underside solar,
zero local wind factor in both the live and static exterior films, `Rough`
exterior texture, and tilt-180 longwave exchange to ground at ambient air
temperature; separate interior floor absorptance `0.6`; `0/0` underfloor
insulation; and resolved site metadata `1650 m / 39.833 / -104.6509`. The
assembled StarMesh solver also pins the exact-T^4 interior longwave
enclosure and unified 0.84 dynamic ISO 15099 window interior convection
metadata (general 1.2192 m window height default; solved zone humidity and
site pressure at evaluation). Case
195 annual cooling sits inside its Annex B8 band and is a passing strict
witness; Case 640 heating energy sits inside its unchanged band at
2676.354 kWh after the Section 7.2.2.1.4 linear recovery ramp, and the
drift-lock baseline bypass is retired so every active metric must pass its
band; Case 600 heating, Case 900 heating, and Case 900FF minimum sit inside
their bands.
`ground_temp_c` combined with an EPW path now replaces the EPW ground
series instead of being ignored.

### Running BESTEST

The active fixtures run annual simulations at their registered timesteps
(hourly, and 900 s for Case 640's linear recovery ramp). Run the complete BESTEST
target:

```bash
cargo nextest run -p hares-core --test bestest --locked
```

The annual 3600/900/300 s convergence sweep is separately ignored:

```bash
cargo test --release -p hares-core --test bestest timestep_sweep::annual_bestest_energy_and_peak_temperature_converge_over_the_sweep -- --exact --ignored --nocapture
```

---

## Empirical Validation (ASHRAE 140 Section 13)

ASHRAE 140-2023 Addendum b (2026-04-24) adds the standard's first
empirical validation tests: Section 13, "Building Thermal Fabric
Empirical Validation Tests". Six twin-cell steady-state cases from the
ETNA facility ("Essais Thermique en climat Naturel et Artificiel",
Melun, France) compare simulated heater energy against measured data
within the measurement's uncertainty: a physical truth standard,
unlike the Section 7 comparative bands.

Location: `tests/etna/` (its own test target, `cargo nextest run
--test etna`), separate from the annual BESTEST module by construction: no
shared file, and the Section 7 core reference bands
(`tests/bestest/reference_bands.rs`) carry no Section 13 identifier
(the separation has its own test).

### The six cases

| Case | Cell | Window insulation | Interior surface heat transfer | Specification |
|------|------|-------------------|--------------------------------|---------------|
| ET110A1 | A | insulated | constant combined coefficients | 13.2.2 |
| ET110B1 | B | insulated | constant combined coefficients | 13.2.3 |
| ET100A1 | A | uninsulated | constant combined coefficients | 13.2.4 |
| ET100B1 | B | uninsulated | constant combined coefficients | 13.2.5 |
| ET100A3 | A | uninsulated | the program's own algorithms | 13.2.6 |
| ET100B3 | B | uninsulated | the program's own algorithms | 13.2.7 |

The comparison quantity is the hourly integrated heater energy Qhtr
[Wh] over each case's best steady-state window: 18 hours (2/10/2000
16:00 through 2/11/2000 09:00, GMT+1) for the ET110 pair and 55 hours
(9/16/2000 08:00 through 9/18/2000 14:00) for the ET100 pair. These
windows are the standard's own steady-state determination (the
addendum's Sections 13.3.2.4.1 through 13.3.7.4.1, from Informative
Annex B23.2's temporal uncertainty analysis); software results before
the window are not part of the comparison. The artificial climate
holds the test cell at 35 degrees Celsius and the six guard zones near
10 degrees Celsius through the comparison window, and the fetched measured
series pins those temperatures per dataset.

### Provenance (hash-pinned)

- The addendum PDF, sha256
  `7257eb68b09faa3c9350cb9bc85a8e6c5b5fd89985c7adc07a070b84aca267df`.
- The public Section 13 Analysis Files bundle,
  `data.ashrae.org/standard140/AnalysisFiles/Section13_Analysis_Files.zip`,
  sha256
  `970927ec622edf237b715f3c9fd2649d0bd4a7a421c5720900b10addf38fa058`:
  the hourly measured series and propagated uncertainty bands
  (`MeasurementData.json`, byte-exact), the acceptance-threshold
  configuration (`ET_config.yaml`, byte-exact), and the example
  programs' hourly results (`ExampleSoftwareData.json`, from which the
  six comparison windows are derived).
- The full hash table and the extraction procedure:
  `tests/fixtures/etna/README.md`.

ASHRAE Standard 140-2023 Addendum b reserves reproduction and distribution
rights in the standard and its accompanying files without prior written
permission. The byte-exact archive members (`MeasurementData.json` and
`ET_config.yaml`) and the derived example comparison windows
(`ExampleSoftwareQhtr.json`) are therefore fetched and hash-verified by
`scripts/fetch_etna_fixtures.py` into `HARES_ETNA_DATA_DIR` (default
`~/.cache/hares/etna`), not redistributed in git. The tracked
`tests/fixtures/etna/et_cases.toml` holds the derived factual case
contracts and cited numeric acceptance values.

The kernel and contract tests never touch the network and run offline.
The archive-dependent tests are marked ignored in the default lane and
fail closed naming `scripts/fetch_etna_fixtures.py` when run without fetched
files. Fetch the pinned archive (or pass a local copy with `--from-zip`),
verify the fetched files, and run the archive lane:

```bash
python3 scripts/fetch_etna_fixtures.py
python3 scripts/fetch_etna_fixtures.py --check
cargo nextest run -p hares-core --test etna --locked --run-ignored all
```

The scheduled `.github/workflows/etna.yml` lane (also runnable by
`workflow_dispatch`) runs the same archive check weekly through
`make test-etna-archive`. It caches the verified fixture files keyed to the
pinned archive hashes, fails closed on download, hash, or missing-file
errors, and requires the runner to report a non-zero number of executed
archive tests so none can be silently skipped.

### The comparison kernel

`tests/etna/kernel.rs` mirrors the archive's own acceptance machinery:
CV(RMSE) of the modeled hourly Qhtr against the MEASURED AVERAGE over
the window (each hour against the average, because intra-period
measurement fluctuations are within the uncertainty band and are not
part of the acceptance signal), passing at the case's threshold with
the B12.2 rounding tolerance of max(1% of the threshold, 0.01%); plus
the uncertainty-band comparison against measured ± u(Qhtr), with
u(Qhtr) the addendum's 2-sigma measurement uncertainty (0.9% / 1.0% /
0.7% / 0.9% / 0.7% / 0.9% per case). The kernel is proved on
hand-computed examples and on planted errors (a 1% bias, a unit error,
a sign error: each is flagged) before any case comparison runs.

The cross-check runs the archive's own example programs (EnergyPlus
23.1, TRNSYS 18.04, CSE 0.926.0, ESP-r 13.3.16, DesignBuilder 8.0.0.067,
DeST 2.0, IES-VE 2023.5.2.0) through the same kernel path: all 37
program-case CV(RMSE) verdicts reproduce the independently computed
values, and all 37 pass their case's acceptance criterion (the
addendum's B8.4.3.1: the example results demonstrate the specification's
vetting). 35 of the 37 modeled averages sit within the measured
uncertainty band; the two exceptions are the archive's own ESP-r
results for the program-selected-algorithm cases, which the same
B8.4.3.1 paragraph anticipates ("a tested program may disagree with
empirical data without necessarily being incorrect"). Nothing in these
comparisons derives from HARES output.

### The HARES case runs' disposition

The comparison contract for all six cases is pinned and the kernel is
in place; the HARES case models are not. The ETNA comparison needs the
guard zones' measured hourly temperatures applied as boundary
conditions on each test-cell surface (the addendum's recommended
Section 13.2.2.7.1 formulation) or as separately controlled zones
(Section 13.2.2.7.3), with each surface's constant combined film
coefficients settable per fixture (the imputed conductivities' own
derivation assumption). The engine's exterior boundary carries one
shared outdoor temperature, the films are engine-computed, and the
synthetic fixture builder constructs a single conditioned zone, so the
case models cannot be expressed through the existing input surfaces.
Building that general model surface is a separate operator-approved
row; the measured data, thresholds, and comparison kernel land first,
and the case comparisons consume them when the surface exists. No
conformance claim is made or implied until then.

### Running the empirical suite

Default offline kernel and contract tests:

```bash
cargo nextest run -p hares-core --test etna --locked
```

Full archive hash checks and example-program comparisons after fetching the
Section 13 Analysis Files bundle (honors `HARES_ETNA_DATA_DIR`):

```bash
python3 scripts/fetch_etna_fixtures.py
python3 scripts/fetch_etna_fixtures.py --check
cargo nextest run -p hares-core --test etna --locked --run-ignored all
```

`make test-etna-archive` runs the same fetch, verification, and ignored-test
sequence locally, matching the scheduled `.github/workflows/etna.yml` lane.

---

## Physics Reference Values

`hares-physics/tests/physics_validation_tests.rs` validates individual
physics functions against published reference values rather than OCHRE.
This catches errors independent of any simulator.

### Psychrometrics

Validated against ASHRAE Handbook of Fundamentals 2021 Ch. 1 and
PsychroLib:

- **Canonical condition** (20 °C, 50% RH): humidity ratio, enthalpy,
  wet-bulb, dew-point checked against ASHRAE HOF 2021 Table 2
- **Saturation pressure at 100 °C**: must equal 101,325 Pa ± 200 Pa
  (NIST/ISA 1976)
- **Round-trip consistency**: T,W → RH → W algebraic closure across a
  grid of 40+ conditions, with ordering constraint Tdp ≤ Twb ≤ Tdb

### Air density

- Sea-level ISA standard (15 °C, 101,325 Pa): 1.2250 ± 0.0005 kg/m³
  (ICAO Doc 7488)
- Denver altitude (1,609 m): pressure and density reductions checked
  against ISA 1976 predictions

### Convection and film coefficients

- **TARP natural convection**: h = 1.31 × ΔT^(1/3) verified at multiple
  ΔT values (EnergyPlus ERM 26.1, Inside Surface Heat Balance: TARP Algorithm; ASHRAE HOF 2021 Ch. 4)
- **DOE-2 exterior film**: monotonically decreasing exterior film
  resistance with increasing wind speed (EnergyPlus ERM 26.1, Outside Surface Heat Balance: DOE-2 Exterior Convection)

### Infiltration

- **ASHRAE AIM-2 wind-stack model**: monotonically increasing
  infiltration with wind speed and temperature difference (Walker &
  Wilson 1998, ASHRAE HOF Ch. 16)
- **ELA model**: buoyancy-driven component increases with ΔT

### Water mains temperature

- **Burch-Christensen 2007 model**: seasonal sinusoidal variation with
  correct peak timing (late summer) and amplitude bounds (EnergyPlus
  §11.2)

### Performance curves

- **Biquadratic evaluation**: algebraic identity verification at
  machine precision (1e-9)
- **AHRI 210/240 conditions**: HVAC capacity curves cross-checked
  against OCHRE coefficient tables

---

## Conservation of Energy

`hares-envelope/tests/solver_energy_conservation.rs` verifies that the
thermal solver conserves energy over time.

### 1R1C energy balance test

A minimal RC network (one resistance, one capacitance) is configured
with BESTEST Case 600 parameters:

- Zone starts at 20 °C, outdoor at 0 °C, no HVAC
- Runs 24 hours at 5-minute timesteps
- Verifies: change in stored thermal energy equals the time-integrated
  conducted heat loss (ΔE + ∫Q_loss·dt ≈ 0)
- **Tolerance: < 0.1% relative error** over 24 hours
- Sanity checks: zone temperature strictly decreasing, always above
  outdoor temperature

### Per-timestep invariant checks

See [Runtime Invariants](#runtime-invariants) below.

---

## Runtime Invariants

HARES checks conservation laws every timestep during simulation. These
run in every build profile, debug and release alike.

The full list of checks, tolerances, ordering contract, and error
reporting is documented in
[Invariants & Observability](invariants-and-observability.md).

Key checks:

- **Electrical balance**: solver net matches port accumulation
  (tolerance: 0.001 W)
- **Zone temperature bounds**: all zone temperatures within [−50, 80] °C
  and finite
- **Timestep validity**: dt > 0 and finite
- **Humidity payload**: all values finite

Violations halt the simulation with a descriptive
`HaresError::InvariantViolation` error, no silent corruption.

---

## Tolerance Patterns

Different validation layers use different tolerance strategies:

| Context | Pattern | Example |
|---------|---------|---------|
| Algebraic identity | Machine precision | Polynomial evaluation: ±1e-9 |
| Published table values | Table rounding + interpolation | ASHRAE psychrometric table: ±0.1-2% |
| Model-to-model (OCHRE) | Per-column relative error | HVAC power: ±5-15% |
| Near-zero reference | Absolute bound | If OCHRE value < 1e-9, check HARES < 1e-3 |
| Conservation law | Relative residual | Energy balance: < 0.1% |
| Physical bounds | Hard limits | Zone temp ∈ [−50, 80] °C |

---

## Standards and References

| Standard / Source | How it is used |
|-------------------|----------------|
| ASHRAE 140-2023 | BESTEST reference bands for envelope validation |
| ASHRAE 140-2023 Addendum a (2025-08-29, sha256 cb993847ccd4a50a10a09e27cbfc199536487490952d1438ee575e52a616e892) | The Normative Annex A3 software acceptance criteria: single-value ranges, the February 1 and July 14 representative curves and limits, the minimum-case rule |
| ASHRAE 140-2023 Addendum b Section 13 (ETNA) | Empirical validation: measured heater energy and uncertainty bands for the twin-cell steady-state cases |
| ASHRAE HOF 2021 Ch. 1 | Psychrometric equations, saturation pressure |
| ASHRAE HOF 2021 Ch. 16 | Infiltration (AIM-2 wind-stack model) |
| ASHRAE HOF 2021 Ch. 4 | Natural convection (TARP h formula) |
| ASHRAE 152-2019 | Duct distribution system efficiency |
| EnergyPlus Engineering Reference | Film coefficients, water mains, performance curves, defrost |
| OCHRE (NREL) | Pinned ballpark and differential reference for equipment and whole-building parity testing, not an envelope correctness oracle |
| PsychroLib | Cross-validation of psychrometric functions |
| ISA 1976 / ICAO Doc 7488 | Standard atmosphere for altitude corrections |
| Walker & Wilson 1998 | AIM-2 infiltration model |
| Burch & Christensen 2007 | Water mains temperature model |
| AHRI 210/240 | HVAC rating conditions for performance curves |

### OCHRE Reference

- **Repository:** https://github.com/NREL/OCHRE
- **Vendored commit:** `58f39d8746520786c26c02ce4c08618d3053c422`
- **Publication:** Blonsky, M., Maguire, J., McKenna, K., Cutler, D., Balamurugan, S. P., & Jin, X. (2021). OCHRE: The Object-oriented, Controllable, High-resolution Residential Energy Model for Dynamic Integration Studies. *Applied Energy*, *290*, 116732. https://doi.org/10.1016/j.apenergy.2021.116732
- **Status:** Published in Applied Energy (peer-reviewed journal). The NREL technical report NREL/TP-5500-84658 (Maguire et al. 2024) is an example of a study using OCHRE.

HARES vendors OCHRE as a git submodule at `vendors/OCHRE/` and uses it as the pinned ballpark and differential reference for equipment-level and whole-building parity tests. The specific commit pinned in the submodule is the auditable reference version against which the parity assertions are made. If OCHRE's algorithms change in a future commit, HARES parity tests may begin failing unless the submodule is updated and parity re-validated.

Commit hash verification: `git submodule status vendors/OCHRE`

---

## Running Validation Tests

```bash
# Physics reference values
cargo test -p hares-physics --test physics_validation_tests

# Equipment parity against OCHRE
cargo test -p hares-equipment --test hvac_parity
cargo test -p hares-equipment --test water_heater_parity

# Envelope energy conservation
cargo test -p hares-envelope --test solver_energy_conservation

# Multi-zone coupling and independent attic steady-state balances
cargo test -p hares-envelope --test multi_zone_coupling

# Envelope oracle (vs OCHRE)
cargo test -p hares-core -F observe --test freefloat_oracle
cargo test -p hares-core -F observe --test conditioned_oracle

# Whole-building parity (requires maturin develop)
uv run pytest tests/python/test_ochre_parity.py

# BESTEST (long-running; run in release)
cargo test -p hares-core --release --test bestest

# All Rust tests
cargo test

# All Python tests
uv run pytest
```

The external EnergyPlus speed and memory benchmark is separate from validation
and opt-in; see [External EnergyPlus Runtime and Memory Benchmark](eplus-benchmark.md).
