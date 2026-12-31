# Development Guide

Tools, build profiles, feature flags, testing, and benchmarking for
working with HARES. For initial setup, see the [README](../README.md).

---

## Toolchain Overview

HARES is a Rust workspace with Python bindings. Here are the tools
involved and what each one does.

### Rust Tools

**[rustup](https://rustup.rs/)** manages Rust toolchain installations
(compiler, standard library, tools). Use it to install and update Rust.

```bash
rustup update stable         # update to the latest stable Rust
rustup show                  # show installed toolchains
```

**[Cargo](https://doc.rust-lang.org/cargo/)** is the Rust build system
and package manager. It compiles code, runs tests, manages dependencies
(defined in `Cargo.toml` files), and runs benchmarks. Most commands you
run during development start with `cargo`.

```bash
cargo check                  # type-check without producing a binary (fastest feedback loop)
cargo build                  # compile the project
cargo nextest run            # compile and run all tests (parallel test execution)
cargo clippy -- -D warnings  # run the linter (must pass with zero warnings)
cargo fmt --check            # check code formatting
cargo fmt                    # auto-format code
cargo bench                  # run benchmarks
```

Cargo operates on a **workspace** — the top-level `Cargo.toml` lists all
the crates (libraries) that make up HARES. You can target a single crate
with `-p`:

```bash
cargo nextest run -p hares-physics  # test only the physics crate
cargo bench -p hares-envelope  # benchmark only the envelope solver
```

**[clippy](https://github.com/rust-lang/rust-clippy)** is a linter that
catches common mistakes and enforces idioms. It ships with rustup. All
code must be clippy-clean before merging.

**[rustfmt](https://github.com/rust-lang/rustfmt)** enforces consistent
formatting. Also ships with rustup. Run `cargo fmt` before committing.

### Python Tools

**[uv](https://docs.astral.sh/uv/)** manages Python versions, virtual
environments, and dependencies. It replaces pip, venv, and pip-tools.

```bash
uv venv --python 3.12       # create a virtualenv with Python 3.12 (3.12–3.13 supported)
uv sync                     # install all project dependencies into the venv
uv run <command>             # run a command inside the virtualenv
uv add <package>             # add a dependency to pyproject.toml
```

All Python commands in this project are prefixed with `uv run` to ensure
they execute inside the project virtualenv.

**[Maturin](https://www.maturin.rs/)** bridges Rust and Python. It
compiles the Rust extension module (`hares-python` crate) and installs it
into the virtualenv as the `hares._hares` package. See
[Python Bindings](python.md) for the full architecture.

```bash
uv run maturin develop       # compile Rust code and install into the venv
```

**[pytest](https://docs.pytest.org/)** runs the Python test suite.
Tests run in parallel via [pytest-xdist](https://pytest-xdist.readthedocs.io/)
and slow tests are excluded by default.

```bash
uv run pytest                # run fast tests in parallel (~5s)
uv run pytest -m slow        # run only the slow tests (ResStock, PyBaMM)
uv run pytest -m ""          # run everything (fast + slow)
uv run pytest -n0            # disable parallelism (easier to read output)
```

The default `addopts` pins `-n 4` rather than `-n auto` (xdist resolves
`auto` to physical cores, so the worker count depends on the machine) and sets
`--max-worker-restart=0`, so a crashed worker fails the run immediately
instead of being replaced while the rest of the run continues.

> **Note:** Python tests require the Rust extension to be built first.
> Run `uv run maturin develop` before `uv run pytest`.

---

## Build Profiles

Rust's everyday build profiles are **debug** and **release**. Criterion
benchmarks use the separate **bench** profile described below.

**Debug** is the default when you run `cargo build` or `cargo nextest run`. It
compiles quickly and enables debug assertions and overflow checks alongside
the engine's unconditional runtime invariants (energy balance, temperature
bounds), so physics bugs surface immediately during development. The root
`Cargo.toml`'s `[profile.dev]` trades a little compile time for a lot of test
run time: workspace crates build at `opt-level = 1` while their dependencies,
which change rarely, build at `opt-level = 2`.

**Release** is enabled with the `--release` flag. It takes longer to
compile but produces optimised binaries. The same physics, conservation,
non-finite and wiring checks run in release; only debug-only assertions and
overflow checks are profile-specific.

The root `Cargo.toml`'s `[profile.release]` adds `strip = "symbols"`,
`lto = "thin"` and `codegen-units = 1`. Two consequences for the local
workflow: a release artifact carries no symbol table, so `RUST_BACKTRACE=1`,
`rust-gdb` and `perf report` show addresses instead of function names (use a
debug build when you need a symbolicated stack), and a release rebuild
re-links every crate's bitcode, so it stays the slower side of the loop. The
three settings are gated on the `frame_golden` bitwise digests, as the
comment at the block records; `panic` stays at its `"unwind"` default because
PyO3 and the fleet's per-dwelling `catch_unwind` both need it. CI's release
build witnesses that setting with
`cargo run --release --locked -p hares-fleet --example release_panic_witness`,
which aborts the step if a release build cannot catch a panic.

```bash
cargo build              # debug: fast compile, lightly optimised, debug assertions on
cargo build --release    # release: slower compile, fully optimised, runtime invariants on
```

The same applies to Python builds via Maturin:

```bash
uv run maturin develop             # debug
uv run maturin develop --release   # release
```

Use debug for everyday development. Use release when you need
representative runtime performance — benchmarking, profiling, or
comparing against OCHRE.

### `.cargo/config.toml` — Build & Test Optimizations

The workspace ships a deliberately minimal `.cargo/config.toml`:

```toml
[build]
jobs = 8
```

**`jobs = 8`** — limits parallel `rustc` invocations to 8. Keeps CPU usage
moderate and prevents SSD overheating from thousands of simultaneous file
writes. Bump to 12 for CI, drop to 4 on a hot laptop.

The file carries no `[profile.dev]`/`[profile.test]` blocks. Profile settings
in this file outrank the user's `~/.cargo/config.toml`, and a committed
`incremental = true` there defeats [sccache](https://github.com/mozilla/sccache)
(it cannot cache incremental units). The non-default profile settings live in
the root `Cargo.toml` instead: the dev profile below, which `[profile.test]`
inherits, the release optimizations in the `[profile.release]` block above,
and the `[profile.bench]` block the [Benchmarking](#benchmarking) section
describes:

```toml
[profile.dev]
opt-level = 1
debug = 0
debug-assertions = true
overflow-checks = true

[profile.dev.package."*"]
opt-level = 2
```

**`opt-level = 1`** on the workspace crates and **`opt-level = 2`** on their
dependencies speed up the simulation-heavy test suite and `maturin develop`
without making the crates under active edit expensive to rebuild. The `"*"`
wildcard does not match workspace members, so workspace crates keep
`opt-level = 1` rather than inheriting the dependency setting.

**`debug = 0`** — no debug info. Dramatically reduces object file size and
linking time; stack traces on panic still work (just without line numbers).
Drop to `debug = 1` temporarily if you need line numbers in a backtrace.

**`debug-assertions = true`** and **`overflow-checks = true`** stay
explicitly on: they arm the simulation's debug-only invariant checks, and the
tests gated on `debug_assertions` are compiled in. Do not disable them to make
a test faster; that silently removes the debug profile's runtime validation.

### sccache

`make` routes all compilation through
[sccache](https://github.com/mozilla/sccache) when it is on `PATH` — a shared
compiler cache whose artifacts survive `cargo clean` and are shared across
worktrees and target directories. The Makefile sets `RUSTC_WRAPPER=sccache`,
`CARGO_INCREMENTAL=0`, and `SCCACHE_CACHE_SIZE=5G`. The wrapper and cache cap
are overridable from the environment; the incremental pin deliberately wins
over a caller's environment because incremental units are not cacheable. All
wiring is skipped when sccache is not installed. Install it once:
`brew install sccache` (macOS) or
`cargo install sccache` (other platforms).

- `sccache --show-stats` shows hit/miss counts and cache size.
- `sccache --zero-stats` resets the counters.
- `SCCACHE_CACHE_SIZE` caps the on-disk cache (the Makefile default is `5G`).

If a run reports `Non-cacheable: incremental`, compilation is running with
incremental state on: run the build through `make` (which pins
`CARGO_INCREMENTAL=0`) or set `CARGO_INCREMENTAL=0` in the environment.

### Makefile targets

`make` is the canonical task runner. The pre-PR gate is `make check`
(`lint` + `test`):

| Target | What it runs |
|--------|--------------|
| `make check` | `lint` + `test` — the full pre-PR gate |
| `make install` | `uv sync --locked --all-extras --all-groups` (builds the extension and installs every Python gate dependency; install the Rust tools below separately) |
| `make dev` | `uv sync --locked --all-extras --all-groups --reinstall-package hares-py` (rebuild after Rust edits) |
| `make lint` | version sync, workspace lint policy, domain guards including `check-rust-notices`, docs guards, `cargo fmt --check`, clippy, warning-free rustdoc, ruff, pyright, `PYTHONPATH=python uv run --no-sync pyright --verifytypes hares --ignoreexternal` |
| `make test` | `test-rust` + `test-py` |
| `make test-rust` | `cargo nextest run --workspace --locked` + `cargo test --doc --workspace --locked` |
| `make test-scriptf` | the `experimental-scriptf`-gated tests in the four `hares-core` targets (fails if the feature adds no executable tests, adds one outside those targets, or ignores one) |
| `make test-etna-archive` | fetch and verify the hash-pinned ASHRAE Section 13 archive, then run the archive-dependent ETNA tests (fails if zero tests execute; the scheduled `etna.yml` lane runs this target) |
| `make test-py` | `uv run --no-sync pytest` (after rebuilding the extension) |
| `make fmt` | `cargo fmt` across the workspace, `tools/panic_hook_gate` and `fuzz` |
| `make check-version` | `python3 scripts/check_version_sync.py` |
| `make check-numeric-changes` | `python3 scripts/check_numeric_changes.py` (the numeric-change ledger and the golden manifests agree in both directions: every ledger name has a manifest, and every manifest there is recognized and named by the ledger) |
| `make check-workspace-lints` | `python3 scripts/check_workspace_lints.py` (every member inherits the root `unsafe_code` policy) |
| `make check-rust-notices` | regenerates the Rust notice bundle with `cargo-about` and diffs it against `THIRD_PARTY_RUST_NOTICES.txt` |
| `make deny` | `cargo deny` across licenses, advisories, bans and sources (root `--all-features`, `tools/panic_hook_gate` and `fuzz`) |
| `make bench` | `cargo bench --workspace --locked` |
| `make fuzz-quick` | locked preflight, the deterministic checkpoint reachability tests, then a 30 s libFuzzer run per target |
| `make fuzz` | one `FUZZ_TARGET` with no time bound (default `parse_hpxml`, run until interrupted) |

The test runner is `cargo nextest run` when `cargo-nextest` is on `PATH`,
falling back to `cargo test` otherwise. nextest's `fail-fast`,
`slow-timeout`, and `test-threads` policy lives in `.config/nextest.toml`,
which `cargo test` ignores.

### Supply-chain checks

`make deny` runs [cargo-deny](https://embarkstudios.github.io/cargo-deny/) over
all four checks — licenses, advisories, bans and sources — against the root
workspace (`--all-features`), the separate `tools/panic_hook_gate` workspace,
and the standalone `fuzz` workspace, all governed by the shared `deny.toml`.
It is the same command CI runs, so a local run reproduces the gate exactly.

`make check-rust-notices` regenerates the Rust crate notice bundle with
[cargo-about](https://embarkstudios.github.io/cargo-about/) and diffs it
against the committed `THIRD_PARTY_RUST_NOTICES.txt`; the bundle ships in the
wheel under `dist-info/licenses/` alongside `LICENSE` and
`THIRD_PARTY_NOTICES.md`. Install the pinned generator locally with
`cargo install cargo-about --version 0.9.3 --locked --features cli`. The
`about.toml` accepted license list mirrors `deny.toml`, and a dependency
change that stales the bundle fails the check instead of shipping.

`deny.toml` allows a permissive licence set (MIT, NCSA, Apache-2.0, the LLVM
exception, BSD-2/3-Clause, ISC, Zlib, CC0-1.0, Unicode-3.0) with a single
crate-scoped exception for `tzf-dist`, which ships timezone polygon data
derived from OpenStreetMap (via timezone-boundary-builder) under ODbL-1.0.
`NCSA` is the LLVM libFuzzer runtime's licence, reached only by the
standalone `fuzz` workspace. Advisories accepted rather than fixed carry a
written exposure analysis and a revisit trigger; a yanked crate fails the
check outright. Duplicate dependency
versions are reported as warnings, and wildcard requirements are denied
(publishable runtime path requirements carry versions; the private
`tools/panic_hook_gate`, dev-only `frame_golden` and standalone `fuzz` path
edges are exempt).

### Workspace lint policy

Root `Cargo.toml` owns the one Rust lint policy — `[workspace.lints.rust]
unsafe_code = "deny"` — and every member opts in with `[lints] workspace =
true`. Each justified `unsafe` site carries an inline `#[expect(unsafe_code,
reason = "...")]` naming its soundness invariant, so the compiler retires the
exception (`unfulfilled_lint_expectations`) when the code changes. The
standalone `tools/panic_hook_gate` workspace forbids `unsafe` outright.
`make check-workspace-lints` (part of `make lint`) fails a member that drops
the inheritance, and CI runs its self-test so the rejection is proven.

### Python lint policy

`pyproject.toml` owns the Ruff configuration: `line-length = 100`,
`target-version = "py312"`, `extend-exclude = ["vendors", "tests/fixtures"]`,
and the `E`, `W`, `F`, `I`, `B`, `UP`, `BLE`, `RUF022` families with `hares`
as the isort first-party package. The only `per-file-ignores` are the scoped
`BLE001` entries for tests that deliberately capture broad exceptions; a
production catch-all boundary carries a narrow inline `# noqa` instead.
`make lint` and CI's `pyright` job both run
`uv run --no-sync ruff check .`.

### Parser fuzzing

The `fuzz/` directory is a standalone Cargo workspace (excluded from the root
`Cargo.toml`) with six [libFuzzer](https://llvm.org/docs/LibFuzzer.html)
targets over HARES's untrusted inputs: `parse_hpxml`, `parse_weather`,
`parse_schedule_csv`, `parse_urdb`, `parse_config_toml`, and
`checkpoint_decode`. Seed corpora live under `fuzz/corpus/<target>/`; crash
and timeout reproducers land in `fuzz/artifacts/<target>/` (gitignored). The
TMY3 and PSM3 seeds symlink to the repository's existing full-year fixtures so
their record-count gates and inner parsers are reachable; the weather target's
`FUZZ_WEATHER_MAX_LEN` (2 MB) accommodates those inputs without enlarging the
other targets' default limit.

`cargo-fuzz` builds with nightly-only sanitizer flags and `-Zbuild-std`, so
the Makefile's `fuzz-quick`/`fuzz` recipes override the repository's pinned
`RUSTUP_TOOLCHAIN` for cargo-fuzz's own cargo processes. `cargo-fuzz 0.13.2`
rejects `--locked`, so both `make fuzz-quick` and the CI jobs run a
dependency-resolving locked preflight (`cargo metadata --locked … --manifest-path
fuzz/Cargo.toml`, without `--no-deps`) against the committed `fuzz/Cargo.lock`
first. Install `cargo-fuzz` and a nightly toolchain with `rust-src` to run it
locally:

```bash
rustup toolchain install nightly --component rust-src
cargo install cargo-fuzz --locked
make fuzz-quick                    # ~30 s per target plus the deterministic tests
make fuzz FUZZ_TARGET=parse_weather  # unbounded, run until interrupted
```

`make fuzz-quick` also runs `fuzz/tests/checkpoint_reachability.rs`, which
proves the `checkpoint_decode` target reaches the inner JSON and postcard
decoders behind valid SHA-256/CRC32 frames, reaches the fleet snapshot payload
decoder behind a recomputed-CRC `HARESFS\0` frame, and that corrupt or
truncated frames return a typed `Err`. CI runs a 15 s-per-target smoke on every push and
pull request (`fuzz-smoke` in `ci.yml`); `.github/workflows/fuzz.yml` runs a
60 s-per-target pass weekly and uploads the artifacts and evolved corpus on
failure.

### Manual-only maintenance scripts

`scripts/check_os_hpxml_tables.sh` regenerates the OpenStudio-HPXML station
tables under `crates/hares-input/data` and fails if the committed copies
differ. It fetches the pinned upstream CSVs over live HTTPS
(`raw.githubusercontent.com`), so it is **manual/maintainer-only**: it is
deliberately not wired into the offline `make lint` or CI. Run it by hand
(with network access) when bumping the OpenStudio-HPXML version:

```bash
bash scripts/check_os_hpxml_tables.sh          # verify
bash scripts/check_os_hpxml_tables.sh --write  # regenerate in place
```

---

## Feature Flags

Feature flags enable optional capabilities at compile time. When a flag
is disabled, the gated code is excluded from the compiled binary entirely.

Enable one or more flags with `-F` (short for `--features`):

```bash
cargo build --release -F observe
```

### Invariant checks (no flag)

Per-timestep conservation-law checks: energy balance, electrical balance,
temperature bounds, humidity. These run in every build profile, debug and
release alike, and halt the simulation with a descriptive typed error
when a check fails.

```bash
cargo nextest run --release
```

See [Invariants & Observability](invariants-and-observability.md) for the
full list of checks, tolerances, and error reporting.

### `observe`

Captures a detailed snapshot of simulation state at every phase of each
timestep: environment conditions, per-equipment contributions, solver
outputs, and zone state. Useful for debugging unexpected simulation
behaviour.

```bash
cargo build --release -F observe
```

Also available in Python builds — required for Gymnasium RL environments:

```bash
uv run maturin develop --release -F observe
```

See [Invariants & Observability](invariants-and-observability.md#observer-system-zero-cost-debugging)
for the snapshot data model and API.

### `observe_detailed`

Per-component detail for envelope solver observations. Requires `observe`.

```bash
cargo build --release -F "observe,observe_detailed"
```

### `profiling`

The one timing feature: it partitions each step's wall clock into phases,
times output finalisation, and accumulates per-actor scheduler-entry
totals over the run, all reported by `Dwelling::profiling_summary()`
(and `PyDwelling.profiling_summary()` in Python builds).

It also exposes work counters on the envelope solver:
`ThermalSolver::kiva_ground_counters()` returns a `KivaGroundCounters`
value accumulating committed per-domain Kiva ADI advances, coupled Kiva
driver temperature re-solves, and rollback backup captures (with the
domains copied per capture). Kiva steps prepare every domain before
committing any, so a failed step commits no domain advances and backup
captures stay zero. Like the timing phases,
the counters exist only in `profiling` builds and unit tests
(`cfg(any(test, feature = "profiling"))`), so default release builds
carry no counter state and their layout and outputs are unchanged.

```bash
cargo build --release -F profiling
```

### `dst`

A no-op compatibility selector. Daylight saving is honoured
unconditionally (the `chrono-tz` dependency is always present), so this
feature gates no code; it is retained so existing `-F dst` commands and the
golden manifests captured under it keep working. A build with or without it
behaves identically.

```bash
cargo build --release -F dst
```

### Python-side feature flags

Maturin passes `-F` flags through to Cargo, but only features defined on
the `hares-python` crate are available. Currently those are `observe`
(state snapshots for Gymnasium RL environments) and `profiling` (the
phase and per-actor timings of `Dwelling.profiling_summary()`):

```bash
uv run maturin develop --release -F observe
uv run maturin develop --release -F profiling
```

---

## Running and Debugging Tests

HARES uses **[cargo nextest](https://nexte.st/)** for test execution. Nextest
runs test binaries in parallel (unlike `cargo test` which runs them sequentially),
giving substantial speed improvements on multi-core machines. It is installed
separately from Rust:

```bash
brew install cargo-nextest     # macOS
cargo install cargo-nextest    # other platforms
```

All ticket validation hooks and the constitution use `cargo nextest run` rather
than `cargo test`. If you need the default test harness for any reason,
`cargo test` still works — but `cargo nextest run` will be faster.

### Filtering tests

Nextest accepts the same filter syntax as `cargo test`:

```bash
cargo nextest run                           # all tests in the workspace
cargo nextest run -p hares-physics          # all tests in one crate
cargo nextest run -p hares-physics solar    # tests with "solar" in the name
cargo nextest run thermal_balance           # tests matching "thermal_balance" across all crates
```

To run a single exact test:

```bash
cargo nextest run -p hares-core -- --exact tests::invariants::test_electrical_balance
```

### Seeing test output

Nextest captures test output by default. Use `--no-capture` to see it:

```bash
cargo nextest run --no-capture
```

For failing tests, nextest shows output automatically in the failure report.

### Running ignored tests

```bash
cargo nextest run --run-ignored all
```

### Experimental ScriptF tests

`experimental-scriptf` is non-default, so `make test`, `make test-rust` and
the default, dst, profiling and observe CI lanes do not run its gated tests.
Run them on their own with:

```bash
make test-scriptf
```

The target runs the four `hares-core` test targets that carry the gated tests
(the lib unit tests plus `bestest_strict_b8`, `wiring_properties` and
`natural_ventilation_stack`). Before running, it collects the tests with and
without the feature across the whole `hares-core` package and fails unless the
feature adds at least one non-ignored test and every feature-added test is
selected by those four targets.

The residual-attribution study's heavy annual arm pairs are excluded from the
standing lane by a second explicit feature, `residual-study`. Select them with
both features and the ignored-test override:

```bash
cargo nextest run -p hares-core --test bestest_strict_b8 \
  --features experimental-scriptf,residual-study --run-ignored only \
  -E 'test(arms_) | test(arm_registry_is_exactly_the_study_cases)'
```

### nextest vs cargo test

| Feature | `cargo test` | `cargo nextest run` |
|---------|-------------|---------------------|
| Test binary parallelism | Sequential (one at a time) | Parallel (all at once) |
| Output format | Interleaved | Structured, per-test |
| Failure output | Mixed in stdout | Isolated per failing test |
| Retries | Manual | `--retries N` |
| Filtering | Package `-p`, text filter, `--test` | Same syntax |
| `#[should_panic]` | Supported | Supported (since nextest 0.9.68) |
| Build caching | Cargo incremental | Same Cargo incremental |

The key difference: `cargo test --workspace` runs 10+ test binaries
sequentially. `cargo nextest run --workspace` runs them all in parallel
and schedules individual tests across available cores.

### Python tests

By default `uv run pytest` runs fast tests in parallel across four
pytest-xdist workers. Slow tests (marked `@pytest.mark.slow`) are
excluded — these include ResStock network fetches and PyBaMM model
generation.

```bash
uv run pytest                                   # fast tests, parallel (~5s)
uv run pytest -m slow                           # slow tests only
uv run pytest -m ""                             # all tests (fast + slow)
uv run pytest tests/python/test_py_dwelling.py  # single file
uv run pytest -k "test_thermal"                 # name filter
uv run pytest -x                                # stop on first failure
uv run pytest -n0 -s                            # sequential, show print output
```

> Python tests require the Rust extension. Run `uv run maturin develop`
> first. If you change Rust code, rebuild before re-running Python tests.

### Useful flags for debugging

```bash
cargo nextest run --test-threads=1     # run tests sequentially (easier to read output)
RUST_BACKTRACE=1 cargo nextest run     # show backtraces on panic
RUST_BACKTRACE=full cargo nextest run  # full backtrace; debug = 1 adds line numbers
cargo nextest run --release            # run tests with optimisation (faster for integration tests)
```

---

## Rust Patterns Used in HARES

If you are new to Rust, see the [Rust Primer](rust-primer.md) for an
overview of the key language features and design patterns used in the
codebase: data enums, traits, iterators, ownership/borrowing,
pre-allocated buffers, and feature-gated code.

---

## Benchmarking

HARES includes [Criterion](https://bheisler.github.io/criterion.rs/book/)
benchmarks. They build under the root `Cargo.toml`'s `[profile.bench]`, which
inherits `[profile.release]` and raises `codegen-units` to 16 so the bench
build's codegen runs across the machine's cores instead of serialising on one.

```bash
cargo bench -p hares-envelope        # envelope solver microbenchmarks
cargo bench --bench single_building  # single-dwelling simulation
cargo bench --bench fleet            # parallel multi-dwelling fleet
cargo bench --bench rl_step          # RL environment step
cargo bench -p hares-python --bench rl_batch_step  # RL batch-step boundary
```

The sizes and diagnostics the PR gate skips are opt-in, so an ordinary
`cargo bench` stays inside the gate's wall time:

- `HARES_BENCH_FULL_SCALE=1` adds the 10,000-home `fleet_fold` stress size and
  the 64- and 256-dwelling year episodes to `rl_episode`.
- `HARES_BENCH_PRINT_ALLOCS=1` restores `rl_episode`'s allocations-per-episode
  reporting, including the untimed sequential counting pass that per-thread
  counters cannot see (the rayon-timed loop stays parallel and uncounted).
- `HARES_FLEET_FOLD_ONCE=<chunk_size>/<homes>` replaces the `fleet` bench's two
  Criterion groups with one run of a single fleet fold in a fresh process,
  printing its wall seconds and the kernel's own peak resident set (`VmHWM`).
  One workload per process is what makes that reading the fold's own rather
  than an inherited high-water mark. `HARES_FLEET_SCHEDULE_MODE=shared` or
  `heterogeneous` switches that one-shot to an annual workload, with every
  home on one schedule document or each home on its own; unset keeps the
  24-hour shared one-shot.

When comparing HARES against OCHRE, build HARES in release mode without
extra feature flags to match production configuration. Debug builds use
lower optimisation and additional debug assertions, so they are not
representative of production performance.

The opt-in external EnergyPlus runtime and memory benchmark lives in
`scripts/bench_energyplus.py` with its fixture manifest under
`benchmarks/eplus/`. It is a separate, hermetic harness with no CI wall-clock
gate and no EnergyPlus binary required for its default tests; see
[External EnergyPlus Runtime and Memory Benchmark](eplus-benchmark.md) for the
protocol, fixture table, weather reconstruction caveat and limitations.

---

## Key Reference Documentation

| Resource | URL | Use |
|----------|-----|-----|
| EnergyPlus Engineering Reference (v26.1) | https://bigladdersoftware.com/epx/docs/26-1/engineering-reference/index.html | Physics model validation — DX coil curves, defrost, zone heat balance, psychrometrics |
| EnergyPlus I/O Reference (v26.1) | https://bigladdersoftware.com/epx/docs/26-1/input-output-reference/index.html | Object/field names for `Coil:Heating:DX`, `Coil:Cooling:DX`, `Curve:Biquadratic`, etc. |
| EnergyPlus Docs (all versions) | https://bigladdersoftware.com/epx/docs/ | Version-specific engineering and I/O reference |
| HPXML Specification v4.2 | https://github.com/hpxmlwg/hpxml/releases/tag/v4.2 | Residential building XML schema — HVAC equipment, duct systems, envelope |
| HPXML Schema Definitions | https://github.com/hpxmlwg/hpxml/tree/master/schemas | XSD files for HPXML validation — field names, types, enumerations |
| OCHRE (NREL) | https://github.com/NREL/OCHRE | Pinned ballpark/differential reference (vendored submodule; the pinned commit hash lives in docs/validation.md). Published in Applied Energy (Blonsky et al. 2021, doi:10.1016/j.apenergy.2021.116732). Used for equipment-level and whole-building parity tests. |

When citing EnergyPlus in code comments, use the following format:

- **Abbreviated form:** `EnergyPlus ERM 26.1 — [Page Title]: [Section Heading]`
- **Full form:** `EnergyPlus Engineering Reference 26.1 — [Page Title]: [Section Heading]`

Examples:
```
// EnergyPlus ERM 26.1 — AirflowNetwork Model: AIM-2 Enhanced Model
// EnergyPlus ERM 26.1 — Outside Surface Heat Balance: DOE-2 Exterior Convection
// EnergyPlus I/O Reference 26.1 — Simulation Parameters: Building
```

Use descriptive heading names from the EnergyPlus Engineering Reference 26.1
web-hosted documentation (not numeric §-style section numbers, which are
unverifiable against heading-based web navigation). The local copy of the
Engineering Reference is at `docs/eplus/26-1_engineering-reference_*.html.md`.

**Version policy:** EnergyPlus 26.1 is the pinned algorithmic reference version.
All `docs/eplus/` content is extracted from v26.1. The `vendors/EnergyPlus/`
tree is a recent v24.x development snapshot used for implementation
cross-checking when the Engineering Reference leaves algorithmic details
ambiguous; it is not the reference version for section numbering or
documentation claims.

### ASHRAE Handbook of Fundamentals edition

**ASHRAE HOF 2021 is the sole authoritative edition** for all psychrometric
constants, molecular weights, film coefficient tables, and psychrometric
equations in HARES. The 2021 edition updated the dry-air molar mass from
28.9645 g/mol (2017) to 28.96546 g/mol, affecting the molecular weight ratio
1/ε (Eq.28: 1.607858) and the humidity density correction factor.

All code citations to "ASHRAE 2017" for these domains are superseded.
Citations for standards where editions are independently meaningful (e.g.
ASHRAE 140-2023 for BESTEST reference bands) are unaffected.

When referencing EnergyPlus object names or field names, use the **specific
object name** (e.g., `Coil:Heating:DX:SingleSpeed`) and **field name** (e.g.,
`Defrost Strategy`), not just the section title. The I/O Reference is the
canonical source for field names; the Engineering Reference provides the
physics equations and model descriptions.

---

## Quick Reference

| I want to... | Command |
|--------------|---------|
| Type-check without compiling | `cargo check` |
| Build for development | `cargo build` |
| Run all Rust tests | `cargo nextest run` |
| Run a single crate's tests | `cargo nextest run -p hares-physics` |
| Lint | `cargo clippy -- -D warnings` |
| Format code | `cargo fmt` |
| Build optimised | `cargo build --release` |
| Release build | `cargo build --release` |
| Release build with observer | `cargo build --release -F observe` |
| Profile the simulation loop | `cargo build --release -F profiling` |
| Build Python bindings (dev) | `uv run maturin develop` |
| Build Python bindings (optimised) | `uv run maturin develop --release` |
| Build Python bindings with observer | `uv run maturin develop --release -F observe` |
| Build a distributable wheel | `uv run maturin build --release` |
| Run Python tests (fast) | `uv run pytest` |
| Run Python tests (all) | `uv run pytest -m ""` |
| Run Python tests (slow only) | `uv run pytest -m slow` |
| Run benchmarks | `cargo bench` |
