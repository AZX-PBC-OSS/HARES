#!/usr/bin/env python3
"""Every golden named by docs/python.md's numeric-change ledger must exist.

This is a static repository check, not a runtime test. The ledger's backtick-
quoted lowercase names identify golden manifests under tests/fixtures/golden.
A renamed fixture or stale ledger entry fails with the missing manifest path.

Usage::

    check_numeric_changes.py              check this repository
    check_numeric_changes.py <root>       check the tree at <root>
    check_numeric_changes.py --self-test  prove a bare fleet name is checked
                                          and a missing manifest is rejected
"""

from __future__ import annotations

import re
import sys
import tempfile
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path

SECTION = "## Numeric changes"
GOLDEN_SUFFIXES = ("_900s", "_3600s", "_hourly", "_300s", "_dst")
UNSUFFIXED_GOLDENS = {"resstock_2025_fleet", "fleet_mixed_offset"}


def fail(message: str) -> None:
    print(f"FAIL: {message}", file=sys.stderr)


def named_goldens(docs: str) -> list[str]:
    """Return the unique golden names mentioned in the numeric-change ledger."""
    start = docs.find(SECTION)
    if start < 0:
        raise ValueError(f"docs/python.md carries no {SECTION!r} section")

    names = []
    for part in docs[start:].split("`"):
        part = part.strip()
        if re.fullmatch(r"[a-z0-9_]+", part) and (
            part.endswith(GOLDEN_SUFFIXES) or part in UNSUFFIXED_GOLDENS
        ):
            names.append(part)
    return list(dict.fromkeys(names))


def check(root: Path) -> bool:
    """Check the ledger at root, naming every referenced manifest that is absent."""
    docs_path = root / "docs" / "python.md"
    try:
        names = named_goldens(docs_path.read_text())
    except (OSError, ValueError) as error:
        fail(str(error))
        return False
    if not names:
        fail(f"{docs_path} names no golden manifests in its {SECTION!r} section")
        return False

    missing = []
    for name in names:
        manifest = root / "tests" / "fixtures" / "golden" / f"{name}.toml"
        if not manifest.is_file():
            missing.append(manifest)
    for manifest in missing:
        fail(f"the numeric-change ledger names a missing golden manifest: {manifest}")
    if missing:
        return False

    print(f"OK: all {len(names)} golden manifests named by the numeric-change ledger exist")
    return True


def check_quietly(root: Path) -> tuple[bool, str]:
    """Return the check verdict and diagnostics without noisy expected failures."""
    stderr = StringIO()
    with redirect_stderr(stderr), redirect_stdout(StringIO()):
        ok = check(root)
    return ok, stderr.getvalue()


def self_test() -> bool:
    """A complete ledger passes; removing its bare-named fleet manifest fails."""
    with tempfile.TemporaryDirectory(prefix="numeric-changes-selftest-") as tmp:
        root = Path(tmp)
        (root / "docs").mkdir()
        (root / "docs" / "python.md").write_text(
            "## Numeric changes\n\nRe-captured: `fleet_mixed_offset`, "
            "`resstock_2025_fleet`, and `full_year_hourly`.\n"
        )
        golden = root / "tests" / "fixtures" / "golden"
        golden.mkdir(parents=True)
        for name in ("fleet_mixed_offset", "resstock_2025_fleet", "full_year_hourly"):
            (golden / f"{name}.toml").touch()

        ok, errors = check_quietly(root)
        if not ok:
            fail(f"self-test: the complete ledger must pass; stderr:\n{errors}")
            return False

        missing = golden / "fleet_mixed_offset.toml"
        missing.unlink()
        ok, errors = check_quietly(root)
        if ok or str(missing) not in errors:
            fail(
                "self-test: removing fleet_mixed_offset.toml must fail and name "
                f"the missing manifest; stderr:\n{errors}"
            )
            return False

    print("OK: self-test passed (bare fleet names are checked and missing manifests fail)")
    return True


def main(argv: list[str]) -> int:
    if len(argv) > 1:
        print(__doc__ or "", file=sys.stderr)
        return 2
    if argv and argv[0] == "--self-test":
        return 0 if self_test() else 1
    root = Path(argv[0]).resolve() if argv else Path(__file__).resolve().parent.parent
    return 0 if check(root) else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
