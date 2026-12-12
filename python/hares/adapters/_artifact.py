"""Shared TOML artifact serialization and cache helpers for adapters.

Adapters persist artifacts beside a ``.hash`` sidecar, and battery adapters
serialize parameter sets as TOML files.  This module owns the canonical
hashing, cache-staleness checks, and TOML serialization so every adapter
uses a single implementation.
"""

from __future__ import annotations

import hashlib
from collections.abc import Mapping
from pathlib import Path

import tomli_w

# A TOML-serializable value: the scalar types plus arrays and tables of them.
type TomlValue = str | int | float | bool | list[TomlValue] | dict[str, TomlValue]


def canonical_hash(parts: Mapping[str, str]) -> str:
    """Return the SHA-256 digest of canonically ordered ``key=value;`` parts.

    Sorting the parts keeps the digest stable regardless of dictionary
    insertion order, so a caller's field order cannot invalidate a cache.
    """
    canonical = "".join(f"{key}={value};" for key, value in sorted(parts.items()))
    return hashlib.sha256(canonical.encode()).hexdigest()


def cache_is_valid(path: Path, expected_hash: str) -> bool:
    """Return whether *path* and its ``.hash`` sidecar match *expected_hash*."""
    hash_path = path.with_suffix(".hash")
    if not path.exists() or not hash_path.exists():
        return False
    return hash_path.read_text().strip() == expected_hash


def write_cache_hash(path: Path, content_hash: str) -> None:
    """Write *content_hash* to the ``.hash`` sidecar beside *path*."""
    path.with_suffix(".hash").write_text(content_hash + "\n")


def dumps_toml(data: Mapping[str, TomlValue]) -> str:
    """Serialize *data* to deterministic, correctly escaped TOML.

    Keys are sorted recursively so the output is stable for a given mapping.
    ``tomli_w`` emits scalars before nested tables as TOML requires and
    escapes quotes, backslashes, and newlines and preserves UTF-8 Unicode.
    """
    return tomli_w.dumps(_sort_table(data))


def _sort_table(data: Mapping[str, TomlValue]) -> dict[str, TomlValue]:
    return {key: _sort_value(value) for key, value in sorted(data.items())}


def _sort_value(value: TomlValue) -> TomlValue:
    if isinstance(value, dict):
        return _sort_table(value)
    if isinstance(value, list):
        return [_sort_value(item) for item in value]
    return value
