# HARES: development convenience targets.
#
# This is the canonical entry point for the local workflow documented in
# docs/development.md. `make lint` and `make test` cover the core ci.yml checks;
# `make check` is the full pre-PR gate.

.DEFAULT_GOAL := check

.PHONY: check install dev lint test test-rust test-scriptf test-etna-archive test-py fmt check-version bench \
        check-no-magic-config check-si-guard check-ocv check-ashrae-reference \
        check-rust-notices check-workspace-lints check-numeric-changes deny \
        fuzz-quick fuzz

# The fuzz targets, in one list so the local and CI loops cannot drift.
FUZZ_TARGETS := parse_hpxml parse_weather parse_schedule_csv parse_urdb parse_config_toml checkpoint_decode
# Seconds each target runs under `make fuzz-quick`; CI's smoke job passes 15.
FUZZ_SECONDS ?= 30
# The unbounded `make fuzz` helper runs one target at a time.
FUZZ_TARGET ?= parse_hpxml
# libFuzzer writes new corpus units into the first corpus directory it is
# given and reads the rest as seeds, so the committed `fuzz/corpus/` seeds are
# never mutated and the evolved corpus lands in this gitignored scratch dir.
FUZZ_CORPUS_DIR := fuzz/corpus-run
# The full-year TMY3/PSM3 fixtures are larger than libFuzzer's 4096-byte
# default cap. Only the weather target needs the larger limit; every other
# target keeps libFuzzer's corpus-derived default.
FUZZ_WEATHER_MAX_LEN ?= 2000000

# Route rustc through sccache when it is on PATH: sccache is a compiler cache
# that keys on file contents, so it serves clean rebuilds and shares dependency
# artifacts across worktrees and target dirs. The guard keeps the default off
# for contributors without sccache installed, and `?=` lets an explicit
# RUSTC_WRAPPER in the caller's environment win. sccache cannot cache
# incremental units, so CARGO_INCREMENTAL is pinned to 0 here; without that,
# every local dev/test build would silently miss the cache.
ifneq ($(shell command -v sccache 2>/dev/null),)
export RUSTC_WRAPPER ?= sccache
export CARGO_INCREMENTAL := 0
SCCACHE_CACHE_SIZE ?= 5G
export SCCACHE_CACHE_SIZE
endif

# uv builds the extension from an sdist unpacked in a cache directory outside
# the repository, where rust-toolchain.toml does not reach and rustup falls back
# to the developer's default toolchain. Export the pin so every target compiles
# with the same toolchain; `?=` leaves it overridable, and a cargo that is not a
# rustup shim simply ignores the variable.
RUSTUP_TOOLCHAIN ?= $(shell sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)
ifneq ($(RUSTUP_TOOLCHAIN),)
export RUSTUP_TOOLCHAIN
endif

# cargo-nextest when it is on PATH, plain `cargo test` otherwise, so a
# contributor without nextest is never broken. nextest's policy (fail-fast off,
# the slow-test budget, the thread cap) lives in .config/nextest.toml, which
# cargo test silently ignores.
ifneq ($(shell command -v cargo-nextest 2>/dev/null),)
CARGO_TEST := cargo nextest run
else
CARGO_TEST := cargo test
endif

# The full pre-PR gate.
check: lint test

# Setup: build the extension and install every dependency the local gates
# read. `--locked` fails instead of quietly rewriting the committed lockfile.
# The full extras/groups set is what `make lint`'s pyright needs (it checks
# scripts/, tests/ and notebooks/, which import the ochre, resstock, rl,
# notebook and sam packages) and what `make test-py` needs (the HELICS tests
# import the wheel at module level and fail rather than skip without it).
install:
	uv sync --locked --all-extras --all-groups

# Rebuild the extension after Rust edits. uv's wheel cache does not key on Rust
# sources, so a bare sync would leave pytest importing a stale .so;
# --reinstall-package forces the maturin rebuild.
dev:
	uv sync --locked --all-extras --all-groups --reinstall-package hares-py

# The local lint gate: version sync, the workspace lint policy, the domain
# guards, formatting, clippy, warning-free rustdoc, ruff, and pyright. The
# verifytypes run keeps the exported package's type completeness at 100%:
# PYTHONPATH=python lets it resolve python/hares/py.typed from the source
# tree, so the check needs no installed package.
lint: check-version check-workspace-lints check-numeric-changes check-no-magic-config check-si-guard check-ocv check-ashrae-reference check-rust-notices
	cargo fmt --check --all
	cargo fmt --check --manifest-path tools/panic_hook_gate/Cargo.toml
	cargo fmt --check --manifest-path fuzz/Cargo.toml
	# The all-targets lane keeps every warning fatal except the two
	# determinism lints, which the test and bench analytical oracles need.
	# The strict --lib --bins lanes guard production code alone.
	cargo clippy --workspace --all-targets --locked -- -D warnings -A clippy::disallowed_methods -A clippy::disallowed_types
	cargo clippy --workspace --lib --bins --locked -- -D warnings
	cargo clippy --workspace --lib --bins --locked --all-features -- -D warnings
	cargo clippy --workspace --lib --bins --locked --release -- -D warnings
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
	uv run --no-sync ruff check .
	uv run --no-sync pyright
	PYTHONPATH=python uv run --no-sync pyright --verifytypes hares --ignoreexternal

test: test-rust test-py

# nextest does not run doctests, so the doc tests are a second invocation.
test-rust:
	$(CARGO_TEST) --workspace --locked
	cargo test --doc --workspace --locked

# The experimental-scriptf feature stays off in `test` and `test-rust`; this
# lane runs the hares-core targets that carry its gated tests and fails if the
# feature adds no collected tests.
test-scriptf:
	CARGO_TEST="$(CARGO_TEST)" bash scripts/test-scriptf.sh

# Fetch and hash-verify the ASHRAE Section 13 archive, then run the
# archive-dependent ETNA tests normally left ignored and fail if the runner
# proves zero tests executed. The scheduled etna.yml lane runs this same
# target.
test-etna-archive:
	CARGO_TEST="$(CARGO_TEST)" bash scripts/etna-archive-lane.sh

# Depends on `dev` so pytest imports the extension built from the current tree,
# never a stale wheel.
test-py: dev
	uv run --no-sync pytest

fmt:
	cargo fmt --all
	cargo fmt --manifest-path tools/panic_hook_gate/Cargo.toml
	cargo fmt --manifest-path fuzz/Cargo.toml

check-version:
	python3 scripts/check_version_sync.py

# The numeric-change ledger and the golden manifests must agree in both
# directions: every ledger name has a manifest, and every manifest in
# tests/fixtures/golden/ is recognized and named by the ledger.
check-numeric-changes:
	python3 scripts/check_numeric_changes.py

# Every workspace member must inherit the root's `unsafe_code = "deny"` policy:
# a member that drops `[lints] workspace = true` silently opts out and could add
# `unsafe` without an inline justification. The standalone panic_hook_gate
# workspace is checked for its `forbid` too.
check-workspace-lints:
	python3 scripts/check_workspace_lints.py

# The four cargo-deny supply-chain checks. tools/panic_hook_gate is its own
# workspace with its own lockfile, so it gets an explicit pass against the
# shared deny.toml; `unused-ignored-advisory` stays at its default warn so
# the advisories that only the root graph reaches do not fail that pass.
deny:
	cargo deny --all-features --locked check licenses advisories bans sources
	cargo deny --manifest-path tools/panic_hook_gate/Cargo.toml --locked check licenses advisories bans sources
	cargo deny --manifest-path fuzz/Cargo.toml --locked check licenses advisories bans sources

# Parser fuzzing. cargo-fuzz drives nightly-only sanitizer flags, so the
# recipes override the repo's pinned RUSTUP_TOOLCHAIN for cargo-fuzz's child
# cargo processes (every other target inherits the pin exported above).
# Passing --target from nightly rustc's host triple keeps prebuilt musl
# cargo-fuzz binaries (such as those installed via cargo-binstall in CI) from
# defaulting to *-musl, which is incompatible with AddressSanitizer.
# cargo-fuzz 0.13.2 rejects --locked, so a dependency-resolving locked Cargo
# preflight runs first: `cargo metadata --locked` (no --no-deps, which would
# skip lockfile resolution) proves the committed fuzz/Cargo.lock still resolves
# before any fuzzing starts. The deterministic checkpoint reachability tests
# run first, then each target gets a bounded smoke run; a crash aborts the
# recipe and leaves its reproducer under fuzz/artifacts/.
fuzz-quick:
	cargo metadata --locked --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null
	cargo test --manifest-path fuzz/Cargo.toml --locked
	@host=$$(RUSTUP_TOOLCHAIN=nightly rustc -vV | sed -n 's/^host: //p'); \
	if [ -z "$$host" ]; then echo "FAIL: could not determine nightly rustc host triple" >&2; exit 1; fi; \
	for target in $(FUZZ_TARGETS); do \
	    echo "== fuzz $$target ($(FUZZ_SECONDS)s) =="; \
	    mkdir -p $(FUZZ_CORPUS_DIR)/$$target; \
	    max_len=0; if [ "$$target" = parse_weather ]; then max_len=$(FUZZ_WEATHER_MAX_LEN); fi; \
	    RUSTUP_TOOLCHAIN=nightly cargo fuzz run --target "$$host" "$$target" $(FUZZ_CORPUS_DIR)/$$target fuzz/corpus/$$target -- -max_total_time=$(FUZZ_SECONDS) -max_len=$$max_len -close_fd_mask=3 || exit $$?; \
	done

# Local fuzzing without a time bound: run one selected target until interrupted.
fuzz:
	cargo metadata --locked --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null
	@echo "== fuzz $(FUZZ_TARGET) =="
	@mkdir -p $(FUZZ_CORPUS_DIR)/$(FUZZ_TARGET)
	@host=$$(RUSTUP_TOOLCHAIN=nightly rustc -vV | sed -n 's/^host: //p'); \
	if [ -z "$$host" ]; then echo "FAIL: could not determine nightly rustc host triple" >&2; exit 1; fi; \
	max_len=0; if [ "$(FUZZ_TARGET)" = parse_weather ]; then max_len=$(FUZZ_WEATHER_MAX_LEN); fi; \
	RUSTUP_TOOLCHAIN=nightly cargo fuzz run --target "$$host" "$(FUZZ_TARGET)" $(FUZZ_CORPUS_DIR)/$(FUZZ_TARGET) fuzz/corpus/$(FUZZ_TARGET) -- -max_len=$$max_len

bench:
	cargo bench --workspace --locked

# Fail if any built-in equipment `init*()` method body uses raw config accessors.
# Custom equipment (Python adapter layer) is excluded from this scan.
# The scan is intentionally conservative: false negatives are acceptable, but
# false positives in non-init helpers must be avoided.
# Exit code 0 from grep = matches found = FAIL.
# Exit code 1 from grep = no matches = PASS.
# Any other exit code (grep runtime error) = FAIL to prevent false passes.
check-no-magic-config:
	@tmp_file=$$(mktemp); \
	trap 'rm -f "$$tmp_file"' EXIT; \
	files=$$(find \
	    crates/hares-equipment/src/hvac \
	    crates/hares-equipment/src/water_heater \
	    crates/hares-equipment/src/battery \
	    crates/hares-equipment/src/ev \
	    crates/hares-equipment/src/pv \
	    crates/hares-equipment/src/generator.rs \
	    crates/hares-equipment/src/portable_heater.rs \
	    crates/hares-equipment/src/ventilation.rs \
	    -type f ! -path '*/tests/*') || exit 1; \
	for file in $$files; do \
	    awk ' \
	        function brace_delta(line,    tmp, open_count, close_count) { \
	            tmp = line; \
	            open_count = gsub(/\{/, "{", tmp); \
	            tmp = line; \
	            close_count = gsub(/\}/, "}", tmp); \
	            return open_count - close_count; \
	        } \
	        BEGIN { capture = 0; seen_brace = 0; depth = 0 } \
	        { \
	            if (!capture && $$0 ~ /^[[:space:]]*(pub[[:space:]]+)?fn (init|init_[[:alnum:]_]+)\(/) { \
	                capture = 1; \
	                seen_brace = 0; \
	                depth = 0; \
	            } \
	            if (capture) { \
	                print FILENAME ":" FNR ":" $$0; \
	                if (index($$0, "{") > 0) { \
	                    seen_brace = 1; \
	                } \
	                if (seen_brace) { \
	                    depth += brace_delta($$0); \
	                    if (depth <= 0) { \
	                        capture = 0; \
	                        seen_brace = 0; \
	                        depth = 0; \
	                    } \
	                } \
	            } \
	        } \
	    ' "$$file" >> "$$tmp_file"; \
	done; \
	grep -E 'config\.get_f64\(|config\.get_str\(|config\.get_bool\(|first_f64\(' "$$tmp_file"; \
	exit_code=$$?; \
	if [ "$$exit_code" -eq 0 ]; then \
	    echo "FAIL: magic-string config access found in built-in equipment"; \
	    exit 1; \
	elif [ "$$exit_code" -eq 1 ]; then \
	    echo "PASS: no magic-string config access in built-in equipment"; \
	else \
	    echo "FAIL: grep returned unexpected exit code $$exit_code"; \
	    exit 1; \
	fi

# Verify that hardcoded ASHRAE RC reference fixture
# (tests/fixtures/parity/ashrae_rc_reference.json) matches the output of
# gen_ashrae_reference.py. Run in CI or locally to detect stale fixtures.
check-ashrae-reference:
	bash scripts/check_ashrae_reference.sh

# Verify that imperial-unit markers have not spread into equipment simulation source.
check-si-guard:
	$(CARGO_TEST) -p hares-equipment --test si_guard --locked

# Verify that hardcoded OCV/U_neg tables in ocv.rs match the values
# generated by gen_ocv.py. Run in CI or locally to detect stale tables.
check-ocv:
	bash scripts/check_ocv.sh

# Verify the committed Rust notice bundle matches cargo-about output for the
# shipped hares-python dependency graph. `cargo fetch` materializes the crate
# sources in a fresh checkout before cargo-about scans their license files;
# pin cargo-about 0.9.3 so regeneration stays byte-identical.
check-rust-notices:
	cargo fetch --locked --manifest-path crates/hares-python/Cargo.toml
	cargo about generate --manifest-path crates/hares-python/Cargo.toml --locked --config about.toml about.hbs | diff -u THIRD_PARTY_RUST_NOTICES.txt -
