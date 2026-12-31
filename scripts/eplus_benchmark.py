#!/usr/bin/env python3
"""Public domain facade for the EnergyPlus benchmark harness.

The implementation is split into cohesive modules: manifest loading and path
validation (``eplus_manifest``), host and engine provenance
(``eplus_provenance``), paired metrics and output comparison
(``eplus_metrics``), and the versioned record schema and persistence
(``eplus_record``).
"""

from __future__ import annotations

from eplus_manifest import (
    MANIFEST_SCHEMA_VERSION,
    MODES,
    OUTPUT_MODES,
    ROOT_ALIASES,
    WEATHER_PROVENANCES,
    WEATHER_YEARS,
    BenchmarkManifest,
    FileCheck,
    FileRef,
    FixtureSpec,
    ManifestError,
    WarmupCriteria,
    check_fixture_files,
    load_manifest,
    require_fixture_files,
    resolve_file_ref,
    sha256_file,
    sha256_text,
)
from eplus_metrics import (
    COMPARABILITY_LABELS,
    RUN_STATUSES,
    OutputComparison,
    PairedSummary,
    RunSample,
    compare_annual_outputs,
    output_hash,
    paired_order,
    paired_ratio,
    rss_to_mib,
    summarize_samples,
)
from eplus_provenance import (
    EngineProvenance,
    HostProvenance,
    collect_hares_provenance,
    collect_host_provenance,
    utc_now_iso,
)
from eplus_record import (
    RECORD_SCHEMA_VERSION,
    BenchmarkRecord,
    FixtureSnapshot,
    RecordValidationError,
    build_benchmark_record,
    load_record,
    render_markdown_report,
    validate_record_dict,
    write_json_atomic,
    write_text_atomic,
)

__all__ = [
    "COMPARABILITY_LABELS",
    "MANIFEST_SCHEMA_VERSION",
    "MODES",
    "OUTPUT_MODES",
    "RECORD_SCHEMA_VERSION",
    "ROOT_ALIASES",
    "RUN_STATUSES",
    "WEATHER_PROVENANCES",
    "WEATHER_YEARS",
    "BenchmarkManifest",
    "BenchmarkRecord",
    "EngineProvenance",
    "FileCheck",
    "FileRef",
    "FixtureSnapshot",
    "FixtureSpec",
    "HostProvenance",
    "ManifestError",
    "OutputComparison",
    "PairedSummary",
    "RecordValidationError",
    "RunSample",
    "WarmupCriteria",
    "build_benchmark_record",
    "check_fixture_files",
    "collect_hares_provenance",
    "collect_host_provenance",
    "compare_annual_outputs",
    "load_manifest",
    "load_record",
    "output_hash",
    "paired_order",
    "paired_ratio",
    "render_markdown_report",
    "require_fixture_files",
    "resolve_file_ref",
    "rss_to_mib",
    "sha256_file",
    "sha256_text",
    "summarize_samples",
    "utc_now_iso",
    "validate_record_dict",
    "write_json_atomic",
    "write_text_atomic",
]
