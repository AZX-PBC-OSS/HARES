#!/usr/bin/env python3
"""Host and engine provenance collection for benchmark records."""

from __future__ import annotations

import os
import platform
import shutil
from collections.abc import Mapping
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path

from eplus_manifest import sha256_file, sha256_text

__all__ = [
    "EngineProvenance",
    "HostProvenance",
    "collect_hares_provenance",
    "collect_host_provenance",
    "utc_now_iso",
]


@dataclass(frozen=True, slots=True)
class HostProvenance:
    """The host facts captured with a benchmark record."""

    os_release: str
    kernel: str
    glibc: str
    machine: str
    cpu_model: str
    logical_cpus: int | None
    physical_cores: int | None
    memory_gib: float | None
    wsl2: bool
    free_disk_gib: float | None
    load_avg_start: tuple[float, float, float] | None
    load_avg_end: tuple[float, float, float] | None
    power_mode: str

    def to_dict(self) -> dict[str, object]:
        return {
            "os_release": self.os_release,
            "kernel": self.kernel,
            "glibc": self.glibc,
            "machine": self.machine,
            "cpu_model": self.cpu_model,
            "logical_cpus": self.logical_cpus,
            "physical_cores": self.physical_cores,
            "memory_gib": self.memory_gib,
            "wsl2": self.wsl2,
            "free_disk_gib": self.free_disk_gib,
            "load_avg_start": (
                None if self.load_avg_start is None else list(self.load_avg_start)
            ),
            "load_avg_end": None if self.load_avg_end is None else list(self.load_avg_end),
            "power_mode": self.power_mode,
        }


@dataclass(frozen=True, slots=True)
class EngineProvenance:
    """Identity of one engine or tool that produced a sample."""

    name: str
    version: str
    executable_path: str | None = None
    executable_sha256: str | None = None
    release_tag: str | None = None
    asset_name: str | None = None
    asset_sha256: str | None = None
    idf_version: str | None = None
    details: Mapping[str, str] = field(default_factory=dict)

    def to_dict(self) -> dict[str, object]:
        return {
            "name": self.name,
            "version": self.version,
            "executable_path": self.executable_path,
            "executable_sha256": self.executable_sha256,
            "release_tag": self.release_tag,
            "asset_name": self.asset_name,
            "asset_sha256": self.asset_sha256,
            "idf_version": self.idf_version,
            "details": dict(self.details),
        }


def utc_now_iso() -> str:
    return datetime.now(UTC).isoformat().replace("+00:00", "Z")


def _read_optional_text(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return None


def _parse_os_release() -> str:
    text = _read_optional_text(Path("/etc/os-release"))
    if text is not None:
        for line in text.splitlines():
            if line.startswith("PRETTY_NAME="):
                value = line.partition("=")[2].strip().strip('"')
                if value:
                    return value
    return platform.platform()


def _parse_cpu_info() -> tuple[str, int | None]:
    text = _read_optional_text(Path("/proc/cpuinfo"))
    if text is None:
        return platform.processor() or "unknown", None
    model = ""
    cores: set[tuple[str, str]] = set()
    physical_id = "0"
    core_id = "0"
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, _, value = line.partition(":")
        key = key.strip()
        value = value.strip()
        if key == "model name" and not model and value:
            model = value
        elif key == "physical id":
            physical_id = value
        elif key == "core id":
            core_id = value
            cores.add((physical_id, core_id))
    return model or platform.processor() or "unknown", (len(cores) if cores else None)


def _parse_memory_gib() -> float | None:
    text = _read_optional_text(Path("/proc/meminfo"))
    if text is not None:
        for line in text.splitlines():
            if line.startswith("MemTotal:"):
                parts = line.split()
                if len(parts) >= 2:
                    try:
                        return float(parts[1]) / (1024.0 * 1024.0)
                    except ValueError:
                        break
    return None


def _parse_power_mode() -> str:
    value = _read_optional_text(Path("/sys/firmware/acpi/platform_profile"))
    if value is not None and value.strip():
        return value.strip()
    return "unknown"


def _load_average() -> tuple[float, float, float] | None:
    try:
        return os.getloadavg()
    except OSError:
        return None


def _logical_cpus() -> int | None:
    try:
        return len(os.sched_getaffinity(0))
    except (AttributeError, OSError):
        return os.cpu_count()


def collect_host_provenance(path: Path | None = None) -> HostProvenance:
    """Collect host identity and current load/disk figures."""
    disk_path = Path.cwd() if path is None else path
    kernel = platform.release()
    kernel_version = _read_optional_text(Path("/proc/version")) or ""
    wsl2 = "microsoft" in kernel.lower() or "microsoft" in kernel_version.lower()
    cpu_model, physical_cores = _parse_cpu_info()
    try:
        free_disk: float | None = shutil.disk_usage(disk_path).free / (1024.0**3)
    except OSError:
        free_disk = None
    load = _load_average()
    return HostProvenance(
        os_release=_parse_os_release(),
        kernel=kernel,
        glibc=platform.libc_ver()[1] or "unknown",
        machine=platform.machine(),
        cpu_model=cpu_model,
        logical_cpus=_logical_cpus(),
        physical_cores=physical_cores,
        memory_gib=_parse_memory_gib(),
        wsl2=wsl2,
        free_disk_gib=free_disk,
        load_avg_start=load,
        load_avg_end=load,
        power_mode=_parse_power_mode(),
    )


def _defaults_tree_sha256(root: Path) -> str:
    entries: list[str] = []
    for file_path in sorted(p for p in root.rglob("*") if p.is_file()):
        relative = file_path.relative_to(root).as_posix()
        entries.append(f"{relative}:{sha256_file(file_path)}")
    return sha256_text("\n".join(entries) + ("\n" if entries else ""))


def collect_hares_provenance() -> EngineProvenance:
    """Read the shipped HARES build identity and extension hashes."""
    import hares

    build = hares.build_info()
    extension = Path(hares._hares.__file__).resolve()
    defaults = Path(hares.defaults_dir()).resolve()
    details = {
        "commit": build.commit or "unknown",
        "dirty": str(build.dirty).lower() if build.dirty is not None else "unknown",
        "profile": build.profile,
        "features": ",".join(build.features),
        "rustc": build.rustc,
        "python_version": platform.python_version(),
        "defaults_tree_sha256": _defaults_tree_sha256(defaults),
    }
    return EngineProvenance(
        name="hares",
        version=build.version,
        executable_path=str(extension),
        executable_sha256=sha256_file(extension),
        details=details,
    )
