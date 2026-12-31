#!/usr/bin/env python3
"""Hermetic EnergyPlus runtime/memory benchmark harness.

The harness provides the contract, CLI, parsers, fixture manifest loader,
preparation, fresh-process measurement and report tooling for a reproducible
paired benchmark against EnergyPlus. It never installs or downloads a
toolchain and never manufactures timing or memory numbers: commands that
need an absent binary fail with a clear diagnostic.

Usage::

    bench_energyplus.py fixtures [--manifest PATH] [--check]
    bench_energyplus.py prepare --fixture ID --mode MODE --work-dir DIR
    bench_energyplus.py run --fixture ID --mode MODE --prepared-dir DIR \\
        --record-out RECORD.json
    bench_energyplus.py report --record RECORD.json [--markdown-out FILE]
    bench_energyplus.py warmup --eio FILE --err FILE [--json]
    bench_energyplus.py check-tools [--energyplus PATH] [--openstudio PATH]
"""

from __future__ import annotations

import argparse
import json
import signal
import sys
import threading
from pathlib import Path
from types import FrameType
from typing import Any, Final

from eplus_benchmark import (
    MODES,
    BenchmarkManifest,
    BenchmarkRecord,
    EngineProvenance,
    FileCheck,
    FixtureSpec,
    HostProvenance,
    ManifestError,
    OutputComparison,
    PairedSummary,
    RecordValidationError,
    RunSample,
    check_fixture_files,
    load_manifest,
    load_record,
    render_markdown_report,
    write_text_atomic,
)
from eplus_prepare import DEFAULT_PREPARE_TIMEOUT_S, HarnessError, prepare_fixture
from eplus_process import (
    clear_cancellation_request,
    discover_tool,
    request_cancellation,
)
from eplus_run import (
    DEFAULT_REPEATS,
    DEFAULT_TIMEOUT_S,
    REPO_ROOT,
    TOOL_PROBE_TIMEOUT_S,
    SampleExtras,
    execute_sample,
    read_tool_version,
    run_benchmark,
)
from eplus_warmup import (
    WarmupParseError,
    WarmupSummary,
    WarmupZoneCheck,
    parse_warmup,
)
from eplus_weather import WeatherConversionError

__all__ = [
    "BenchmarkRecord",
    "EngineProvenance",
    "FixtureSpec",
    "HarnessError",
    "HostProvenance",
    "OutputComparison",
    "PairedSummary",
    "RunSample",
    "SampleExtras",
    "WarmupSummary",
    "WarmupZoneCheck",
    "execute_sample",
    "main",
    "prepare_fixture",
    "run_benchmark",
]

DEFAULT_MANIFEST: Final[Path] = REPO_ROOT / "benchmarks" / "eplus" / "fixtures.toml"
_CANCELLATION_SIGNALS: Final[tuple[int, ...]] = tuple(
    int(signum)
    for signum in (signal.SIGTERM, getattr(signal, "SIGHUP", None))
    if signum is not None
)


def _install_cancellation_handlers(saved: dict[int, Any] | None = None) -> dict[int, Any]:
    if saved is None:
        saved = {}
    if threading.current_thread() is not threading.main_thread():
        return saved
    clear_cancellation_request()
    cancelling = False

    def cancel(signum: int, _frame: FrameType | None) -> None:
        nonlocal cancelling
        if cancelling:
            return
        request_cancellation(signum)
        cancelling = True
        raise SystemExit(128 + signum)

    for signum in _CANCELLATION_SIGNALS:
        try:
            previous = signal.getsignal(signum)
            signal.signal(signum, cancel)
        except (ValueError, OSError):
            continue
        saved[signum] = previous
    return saved


def _restore_cancellation_handlers(saved: dict[int, Any]) -> None:
    for signum, previous in list(saved.items()):
        try:
            signal.signal(signum, previous)
        except (ValueError, OSError):
            pass
    saved.clear()
    clear_cancellation_request()


def _render_fixtures(manifest: BenchmarkManifest, *, check: bool) -> tuple[str, bool]:
    lines: list[str] = []
    all_ok = True
    for fixture in manifest.fixtures:
        checks: tuple[FileCheck, ...] = check_fixture_files(fixture, verify_hashes=check)
        failed = [item for item in checks if not item.ok]
        if failed:
            all_ok = False
        state = "ok" if not failed else f"incomplete ({len(checks) - len(failed)}/{len(checks)})"
        lines.append(
            f"{fixture.id}: modes={','.join(fixture.modes)} toolchain={fixture.toolchain_name} "
            f"state={state}"
        )
        for item in checks:
            marker = "ok" if item.ok else "FAIL"
            location = str(item.path) if item.path is not None else "unresolved"
            lines.append(f"  {item.key}: {marker} {location}")
            if item.error and check:
                lines.append(f"    {item.error}")
    return "\n".join(lines), all_ok


def _render_warmup(summary: WarmupSummary) -> str:
    lines = [
        f"run-period environment: {summary.run_period_environment}",
        f"warmup days: {summary.days_run}",
        f"converged: {str(summary.converged).lower()}",
        f"severe messages: {summary.severe_message_count}",
    ]
    if summary.cap_insufficient:
        lines.append(f"maximum warmup days cap insufficient: {summary.cap_insufficient_days}")
    for zone in summary.zones:
        failed = ", ".join(zone.failing_checks) or "none"
        lines.append(
            f"zone {zone.zone_name}: {'PASS' if zone.passed else 'FAIL'}; failed checks: {failed}"
        )
    for warning in summary.severe_warnings:
        lines.append(
            f"severe zone {warning.zone_name}: non-converged after "
            f"{warning.warmup_days} warmup days"
        )
        for comparison in warning.comparisons:
            verdict = "Pass" if comparison.converged else "Fail"
            lines.append(
                f"  {comparison.name}: {comparison.value} vs tolerance "
                f"{comparison.tolerance} - {verdict}"
            )
    if (
        summary.sizing_zones
        or summary.sizing_severe_warnings
        or summary.sizing_cap_insufficient
    ):
        lines.extend(
            [
                "",
                "sizing-period warm-up (diagnostic; excluded from run-period verdict):",
            ]
        )
        for environment in summary.environments:
            if environment.kind == "RunPeriod":
                continue
            if environment.days_run is None and not environment.zones:
                continue
            days = "-" if environment.days_run is None else str(environment.days_run)
            lines.append(f"environment {environment.environment}: {days} warmup days")
            for zone in environment.zones:
                failed = ", ".join(zone.failing_checks) or "none"
                lines.append(
                    f"  zone {zone.zone_name}: {'PASS' if zone.passed else 'FAIL'}; "
                    f"failed checks: {failed}"
                )
        for warning in summary.sizing_severe_warnings:
            lines.append(
                f"  severe zone {warning.zone_name}: non-converged after "
                f"{warning.warmup_days} warmup days"
            )
        if summary.sizing_cap_insufficient:
            lines.append("  maximum warmup days cap insufficient during sizing")
    return "\n".join(lines)


def _parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)

    fixtures_parser = subcommands.add_parser(
        "fixtures", help="list manifest fixtures and their file state"
    )
    fixtures_parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    fixtures_parser.add_argument(
        "--check", action="store_true", help="verify every file hash and fail on any mismatch"
    )

    prepare_parser = subcommands.add_parser(
        "prepare", help="normalize inputs, rebuild weather, and stage the IDF"
    )
    prepare_parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    prepare_parser.add_argument("--fixture", required=True)
    prepare_parser.add_argument("--mode", choices=list(MODES), required=True)
    prepare_parser.add_argument("--work-dir", type=Path, required=True)
    prepare_parser.add_argument("--openstudio", default=None)
    prepare_parser.add_argument("--openstudio-hpxml", default=None)
    prepare_parser.add_argument("--timeout-s", type=float, default=DEFAULT_PREPARE_TIMEOUT_S)

    run_parser = subcommands.add_parser(
        "run", help="run fresh-process engine samples and write a benchmark record"
    )
    run_parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    run_parser.add_argument("--fixture", required=True)
    run_parser.add_argument("--mode", choices=list(MODES), required=True)
    run_parser.add_argument("--prepared-dir", type=Path, required=True)
    run_parser.add_argument(
        "--engines",
        nargs="+",
        choices=["hares", "energyplus"],
        default=None,
        help=(
            "engines to run (default: energyplus for published_idf_replay; "
            "hares energyplus for matched_hpxml)"
        ),
    )
    run_parser.add_argument("--repeats", type=int, default=DEFAULT_REPEATS)
    run_parser.add_argument("--timeout-s", type=float, default=DEFAULT_TIMEOUT_S)
    run_parser.add_argument("--record-out", type=Path, required=True)
    run_parser.add_argument("--energyplus", default=None)
    run_parser.add_argument("--energyplus-release-tag", default=None)
    run_parser.add_argument("--energyplus-asset-name", default=None)
    run_parser.add_argument("--energyplus-asset-sha256", default=None)
    run_parser.add_argument("--hares-python", type=Path, default=None)
    run_parser.add_argument("--scratch-root", type=Path, default=None)
    run_parser.add_argument("--effective-cores", type=float, default=1.0)

    report_parser = subcommands.add_parser(
        "report", help="validate a record and render its Markdown summary"
    )
    report_parser.add_argument("--record", type=Path, required=True)
    report_parser.add_argument("--markdown-out", type=Path, default=None)

    warmup_parser = subcommands.add_parser(
        "warmup", help="parse EnergyPlus .eio/.err warm-up evidence"
    )
    warmup_parser.add_argument("--eio", type=Path, required=True)
    warmup_parser.add_argument("--err", type=Path, required=True)
    warmup_parser.add_argument("--json", action="store_true")

    tools_parser = subcommands.add_parser(
        "check-tools", help="report EnergyPlus and OpenStudio availability"
    )
    tools_parser.add_argument("--energyplus", default=None)
    tools_parser.add_argument("--openstudio", default=None)
    return parser.parse_args(argv)


def _run_command(args: argparse.Namespace) -> int:
    try:
        if args.command == "fixtures":
            manifest = load_manifest(args.manifest)
            output, ok = _render_fixtures(manifest, check=bool(args.check))
            print(output)
            return 0 if (ok or not args.check) else 1
        if args.command == "prepare":
            manifest = load_manifest(args.manifest)
            fixture = manifest.fixture(args.fixture)
            prepared = prepare_fixture(
                fixture,
                args.mode,
                args.work_dir,
                openstudio=args.openstudio,
                openstudio_hpxml=args.openstudio_hpxml,
                timeout_s=float(args.timeout_s),
            )
            print(f"prepared {fixture.id} ({args.mode}) in {args.work_dir}")
            print(json.dumps(prepared, indent=2, sort_keys=True))
            return 0
        if args.command == "run":
            manifest = load_manifest(args.manifest)
            run_benchmark(
                manifest=manifest,
                fixture_id=args.fixture,
                mode=args.mode,
                prepared_dir=args.prepared_dir,
                engines=args.engines,
                repeats=int(args.repeats),
                timeout_s=float(args.timeout_s),
                record_out=args.record_out,
                energyplus=args.energyplus,
                energyplus_release_tag=args.energyplus_release_tag,
                energyplus_asset_name=args.energyplus_asset_name,
                energyplus_asset_sha256=args.energyplus_asset_sha256,
                hares_python=args.hares_python,
                scratch_root=args.scratch_root,
                effective_cores=float(args.effective_cores),
            )
            print(f"wrote benchmark record {args.record_out}")
            return 0
        if args.command == "report":
            record = load_record(args.record)
            markdown = render_markdown_report(record)
            if args.markdown_out is not None:
                write_text_atomic(args.markdown_out, markdown)
            sys.stdout.write(markdown)
            return 0
        if args.command == "warmup":
            summary = parse_warmup(args.eio, args.err)
            if args.json:
                print(json.dumps(summary.to_dict(), indent=2, sort_keys=True))
            else:
                print(_render_warmup(summary))
            return 0
        energyplus = discover_tool(
            "EnergyPlus",
            explicit=args.energyplus,
            env_var="ENERGYPLUS_EXE",
            candidate_names=("energyplus", "EnergyPlus"),
        )
        openstudio = discover_tool(
            "OpenStudio",
            explicit=args.openstudio,
            env_var="OPENSTUDIO_EXE",
            candidate_names=("openstudio", "OpenStudio"),
        )
        ok = True
        for lookup, version_args in ((energyplus, ["-v"]), (openstudio, ["--version"])):
            if lookup.found and lookup.path is not None:
                try:
                    version = read_tool_version(lookup.path, version_args, TOOL_PROBE_TIMEOUT_S)
                except HarnessError as error:
                    print(f"{lookup.name}: {lookup.path} (version check failed: {error})")
                    ok = False
                else:
                    print(f"{lookup.name}: {lookup.path} (version: {version})")
            else:
                print(lookup.diagnostic())
                ok = False
        return 0 if ok else 1
    except (
        HarnessError,
        ManifestError,
        WeatherConversionError,
        WarmupParseError,
        RecordValidationError,
        ValueError,
        OSError,
    ) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(sys.argv[1:] if argv is None else argv)
    saved_handlers: dict[int, Any] = {}
    try:
        _install_cancellation_handlers(saved_handlers)
        return _run_command(args)
    finally:
        _restore_cancellation_handlers(saved_handlers)


if __name__ == "__main__":
    sys.exit(main())
