"""The local development gates must reject the drift they claim to catch.

These tests drive the real ``Makefile`` with a controlled ``PATH`` and inspect
``.config/nextest.toml`` and the profile manifests. No repository file is
mutated, and no compiler or network access is needed.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import tomllib
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]

# System binaries are linked into the controlled directory individually: adding
# /usr/bin itself would leak a distribution-installed sccache or cargo-nextest
# into the cases that require those tools to be absent.
_SYSTEM_PATH = "/usr/bin:/bin"
_SYSTEM_TOOLS = ("make", "sed")


def _tool_path(tmp_path: Path, *tools: str) -> str:
    """A PATH containing only the requested tools and the system tools Make needs."""
    tmp_path.mkdir(parents=True, exist_ok=True)
    for name in _SYSTEM_TOOLS:
        tool = shutil.which(name, path=_SYSTEM_PATH)
        assert tool is not None, f"required system tool not found: {name}"
        (tmp_path / name).symlink_to(tool)
    for name in tools:
        tool = tmp_path / name
        tool.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        tool.chmod(0o755)
    return str(tmp_path)


def _clean_env(path: str) -> dict[str, str]:
    # Make imports environment values as expandable Make syntax. Start empty so
    # parent shells and parent Make runs cannot inject options or commands.
    return {"PATH": path}


def _make_database(path: str, overrides: dict[str, str]) -> str:
    env = _clean_env(path)
    env.update(overrides)
    done = subprocess.run(
        ["make", "--no-print-directory", "-pn"],
        cwd=REPO,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    return done.stdout


def test_sccache_defaults_when_it_is_on_path(tmp_path: Path) -> None:
    output = _make_database(_tool_path(tmp_path, "sccache"), {})

    assert re.search(r"^RUSTC_WRAPPER = sccache$", output, re.MULTILINE)
    assert re.search(r"^SCCACHE_CACHE_SIZE = 5G$", output, re.MULTILINE)
    assert re.search(r"^CARGO_INCREMENTAL := 0$", output, re.MULTILINE)


def test_sccache_is_left_off_without_the_tool(tmp_path: Path) -> None:
    output = _make_database(_tool_path(tmp_path), {})

    assert re.search(r"^RUSTC_WRAPPER = ", output, re.MULTILINE) is None
    assert re.search(r"^SCCACHE_CACHE_SIZE = ", output, re.MULTILINE) is None
    assert re.search(r"^CARGO_INCREMENTAL := 0$", output, re.MULTILINE) is None


def test_sccache_preserves_wrapper_and_cache_cap_but_pins_incremental(
    tmp_path: Path,
) -> None:
    output = _make_database(
        _tool_path(tmp_path, "sccache"),
        {
            "RUSTC_WRAPPER": "caller-wrapper",
            "SCCACHE_CACHE_SIZE": "9G",
            "CARGO_INCREMENTAL": "1",
        },
    )

    assert re.search(r"^RUSTC_WRAPPER = caller-wrapper$", output, re.MULTILINE)
    assert re.search(r"^SCCACHE_CACHE_SIZE = 9G$", output, re.MULTILINE)
    # sccache cannot cache incremental units, so the pin is unconditional and
    # deliberately wins over the caller's CARGO_INCREMENTAL.
    assert re.search(r"^CARGO_INCREMENTAL := 0$", output, re.MULTILINE)


def _exported_toolchain(path: str, override: str | None) -> str:
    env = _clean_env(path)
    if override is not None:
        env["RUSTUP_TOOLCHAIN"] = override
    done = subprocess.run(
        [
            "make",
            "--no-print-directory",
            '--eval=show-env: ; @printf "%s" "$$RUSTUP_TOOLCHAIN"',
            "show-env",
        ],
        cwd=REPO,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    return done.stdout


def test_rustup_toolchain_is_exported_from_the_pin(tmp_path: Path) -> None:
    pin = tomllib.loads((REPO / "rust-toolchain.toml").read_text(encoding="utf-8"))
    channel = pin["toolchain"]["channel"]

    assert _exported_toolchain(_tool_path(tmp_path), None) == channel


def test_rustup_toolchain_export_is_caller_overridable(tmp_path: Path) -> None:
    assert _exported_toolchain(_tool_path(tmp_path), "nightly") == "nightly"


def _dry_run_test_rust(path: str) -> str:
    done = subprocess.run(
        ["make", "--no-print-directory", "-n", "test-rust"],
        cwd=REPO,
        env=_clean_env(path),
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    return done.stdout


def test_make_test_rust_falls_back_to_cargo_test_without_nextest(tmp_path: Path) -> None:
    output = _dry_run_test_rust(_tool_path(tmp_path))

    assert "cargo test --workspace --locked\n" in output
    assert "cargo test --doc --workspace --locked\n" in output
    assert "cargo nextest" not in output


def test_make_test_rust_prefers_nextest_when_it_is_on_path(tmp_path: Path) -> None:
    output = _dry_run_test_rust(_tool_path(tmp_path, "cargo-nextest"))

    assert "cargo nextest run --workspace --locked\n" in output
    assert "cargo test --doc --workspace --locked\n" in output


def test_controlled_path_does_not_leak_a_system_nextest(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    system = tmp_path / "system"
    system.mkdir()
    for name in _SYSTEM_TOOLS:
        tool = shutil.which(name, path=_SYSTEM_PATH)
        assert tool is not None
        (system / name).symlink_to(tool)
    (system / "cargo-nextest").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    (system / "cargo-nextest").chmod(0o755)
    monkeypatch.setitem(globals(), "_SYSTEM_PATH", str(system))

    output = _dry_run_test_rust(_tool_path(tmp_path / "controlled"))

    assert "cargo test --workspace --locked\n" in output
    assert "cargo nextest" not in output


def test_make_check_si_guard_falls_back_without_nextest(tmp_path: Path) -> None:
    done = subprocess.run(
        ["make", "--no-print-directory", "-n", "check-si-guard"],
        cwd=REPO,
        env=_clean_env(_tool_path(tmp_path)),
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )

    assert done.stdout == "cargo test -p hares-equipment --test si_guard --locked\n"


def test_sccache_environment_reaches_recipes(tmp_path: Path) -> None:
    done = subprocess.run(
        [
            "make",
            "--no-print-directory",
            "--eval=show-env: ; @printf \"%s\\n\" \"RUSTC_WRAPPER=$$RUSTC_WRAPPER\" "
            "\"CARGO_INCREMENTAL=$$CARGO_INCREMENTAL\" \"SCCACHE_CACHE_SIZE=$$SCCACHE_CACHE_SIZE\"",
            "show-env",
        ],
        cwd=REPO,
        env=_clean_env(_tool_path(tmp_path, "sccache")),
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )

    assert done.stdout == (
        "RUSTC_WRAPPER=sccache\nCARGO_INCREMENTAL=0\nSCCACHE_CACHE_SIZE=5G\n"
    )


def test_nextest_profiles_carry_the_runner_policy() -> None:
    config = tomllib.loads((REPO / ".config/nextest.toml").read_text(encoding="utf-8"))

    for name in ("default", "ci"):
        profile = config["profile"][name]
        # The memory bound for full-year simulations is a hard guardrail.
        assert profile["test-threads"] == 8
        assert profile["fail-fast"] is False
        assert profile["slow-timeout"] == {"period": "180s", "terminate-after": 3}
    assert config["profile"]["ci"]["junit"]["path"] == "nextest-results.xml"


def test_cargo_config_does_not_defeat_sccache() -> None:
    parsed = tomllib.loads((REPO / ".cargo/config.toml").read_text(encoding="utf-8"))

    assert parsed["build"]["jobs"] == 8
    # A committed [profile.*] block outranks the user's ~/.cargo/config.toml; a
    # committed `incremental = true` there is what made sccache reject compiles.
    assert "profile" not in parsed

    cargo = tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))
    assert cargo["profile"]["dev"]["debug"] == 0


@pytest.mark.parametrize(
    "workflow", [".github/workflows/ci.yml", ".github/workflows/reproducibility.yml"]
)
def test_push_concurrency_is_commit_scoped_and_only_prs_cancel(workflow: str) -> None:
    text = (REPO / workflow).read_text(encoding="utf-8")
    block = re.search(r"^concurrency:\n(?P<body>(?:  .+\n)+)", text, re.MULTILINE)

    assert block is not None
    group = re.search(r"^  group:\s*(.+)$", block.group("body"), re.MULTILINE)
    assert group is not None
    # A ref-only group still cancels an older pending push when a third push
    # arrives. PRs coalesce by number; every other run gets its own commit group.
    assert "github.event.pull_request.number" in group.group(1)
    assert "|| github.sha" in group.group(1)
    assert (
        "cancel-in-progress: ${{ github.event_name == 'pull_request' }}"
        in block.group("body")
    )


@pytest.mark.parametrize("document", ["README.md", "docs/python.md"])
def test_documented_rust_minimum_matches_workspace_msrv(document: str) -> None:
    cargo = tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))
    msrv = cargo["workspace"]["package"]["rust-version"]
    text = (REPO / document).read_text(encoding="utf-8")
    prerequisite = re.search(
        r"^\|\s*Rust\s*\|\s*([0-9]+\.[0-9]+)\+\s*\|", text, re.MULTILINE
    )

    assert prerequisite is not None, f"{document} has no Rust prerequisite row"
    assert prerequisite.group(1) == msrv


def test_bench_gate_build_binaries_enforces_lockfile() -> None:
    script = (REPO / ".github/scripts/bench-gate.sh").read_text(encoding="utf-8")
    command = re.search(r'manifest="\$\(cargo bench (?P<args>[^\n]+)\)"', script)

    assert command is not None, "bench-gate's build command was not found"
    assert "--locked" in command.group("args").split()
