#!/usr/bin/env python3
"""The numeric-change ledger and the golden manifests must agree in both directions.

This is a static repository check, not a runtime test. The ledger's backtick-
quoted lowercase names identify golden manifests under tests/fixtures/golden.
Every name the ledger mentions must have a manifest on disk, and every manifest
on disk must be recognized by the ledger grammar and named by the ledger: a
renamed fixture or stale ledger entry fails with the missing manifest path, an
unrecognized manifest fails closed so a new bare-named golden cannot land
unregistered, and a recognized manifest missing from the ledger fails so the
numeric-change record cannot silently omit it.

Usage::

    check_numeric_changes.py              check this repository
    check_numeric_changes.py <root>       check the tree at <root>
    check_numeric_changes.py --self-test  prove the bare-name, missing-manifest,
                                          unrecognized-manifest, unlisted-
                                          manifest, and section-boundary
                                          contracts
"""

from __future__ import annotations

import re
import sys
import tempfile
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
from typing import Final

SECTION: Final[str] = "## Numeric changes"
GOLDEN_SUFFIXES: Final[tuple[str, ...]] = ("_900s", "_3600s", "_hourly", "_300s", "_dst")
# Bare-named goldens carry no suffix the grammar can key on, so each is
# registered here; the on-disk manifest check keeps the set honest.
UNSUFFIXED_GOLDENS: Final[frozenset[str]] = frozenset(
    {"resstock_2025_fleet", "fleet_mixed_offset", "economizer_shoulder_season"}
)
_NAME_RE: Final[re.Pattern[str]] = re.compile(r"[a-z0-9_]+")
_INLINE_CODE_RE: Final[re.Pattern[str]] = re.compile(r"`([^`\n]+)`")


def fail(message: str) -> None:
    print(f"FAIL: {message}", file=sys.stderr)


def is_golden_name(name: str) -> bool:
    """Whether ``name`` is a golden manifest stem the ledger grammar recognizes."""
    return bool(_NAME_RE.fullmatch(name)) and (
        name.endswith(GOLDEN_SUFFIXES) or name in UNSUFFIXED_GOLDENS
    )


def _ledger_section(docs: str) -> str:
    """The ``## Numeric changes`` body, ending at the next level-2 heading."""
    lines = docs.splitlines()
    try:
        start = next(i for i, line in enumerate(lines) if line.rstrip() == SECTION)
    except StopIteration:
        raise ValueError(f"docs/python.md carries no {SECTION!r} section") from None
    end = next(
        (i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")),
        len(lines),
    )
    return "\n".join(lines[start + 1 : end])


def named_goldens(docs: str) -> list[str]:
    """Return the unique golden names mentioned in the numeric-change ledger."""
    names = []
    for match in _INLINE_CODE_RE.finditer(_ledger_section(docs)):
        name = match.group(1).strip()
        if is_golden_name(name):
            names.append(name)
    return list(dict.fromkeys(names))


def check(root: Path) -> bool:
    """Check the ledger at root, naming every missing or unregistered manifest."""
    docs_path = root / "docs" / "python.md"
    try:
        names = named_goldens(docs_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        fail(str(error))
        return False
    if not names:
        fail(f"{docs_path} names no golden manifests in its {SECTION!r} section")
        return False

    failures = []
    golden_dir = root / "tests" / "fixtures" / "golden"
    named = set(names)
    for name in names:
        manifest = golden_dir / f"{name}.toml"
        if not manifest.is_file():
            failures.append(
                f"the numeric-change ledger names a missing golden manifest: {manifest}"
            )
    for manifest in sorted(golden_dir.glob("*.toml")):
        if not is_golden_name(manifest.stem):
            failures.append(
                f"golden manifest {manifest} is not recognized by the ledger "
                "grammar; extend GOLDEN_SUFFIXES with its suffix, register its "
                "bare name in UNSUFFIXED_GOLDENS, or rename the manifest"
            )
        elif manifest.stem not in named:
            failures.append(
                f"golden manifest {manifest} is not named by the numeric-change "
                f"ledger; add it to docs/python.md's {SECTION!r} section"
            )
    for failure in failures:
        fail(failure)
    if failures:
        return False

    print(
        "OK: every golden manifest named by the numeric-change ledger exists and "
        f"all {len(names)} on-disk golden manifests are listed"
    )
    return True


def check_quietly(root: Path) -> tuple[bool, str]:
    """Return the check verdict and diagnostics without noisy expected failures."""
    stderr = StringIO()
    with redirect_stderr(stderr), redirect_stdout(StringIO()):
        ok = check(root)
    return ok, stderr.getvalue()


def _write_fixture(root: Path, docs: str, manifests: tuple[str, ...]) -> None:
    """A minimal docs/python.md ledger plus golden manifests at ``root``."""
    (root / "docs").mkdir(parents=True)
    (root / "docs" / "python.md").write_text(docs, encoding="utf-8")
    golden = root / "tests" / "fixtures" / "golden"
    golden.mkdir(parents=True)
    for name in manifests:
        (golden / f"{name}.toml").touch()


def self_test() -> bool:
    """Prove the ledger grammar, manifest coverage, and section scoping."""
    with tempfile.TemporaryDirectory(prefix="numeric-changes-selftest-") as tmp:
        base = Path(tmp)

        complete = base / "complete"
        _write_fixture(
            complete,
            "## Numeric changes\n\nRe-captured: `fleet_mixed_offset`, "
            "`resstock_2025_fleet`, `economizer_shoulder_season`, and "
            "`full_year_hourly`.\n",
            (
                "fleet_mixed_offset",
                "resstock_2025_fleet",
                "economizer_shoulder_season",
                "full_year_hourly",
            ),
        )
        ok, errors = check_quietly(complete)
        if not ok:
            fail(f"self-test: the complete ledger must pass; stderr:\n{errors}")
            return False

        missing = base / "missing"
        _write_fixture(
            missing,
            "## Numeric changes\n\nRe-captured: `full_year_hourly` and "
            "`economizer_shoulder_season`.\n",
            ("full_year_hourly",),
        )
        ok, errors = check_quietly(missing)
        absent = (
            missing
            / "tests"
            / "fixtures"
            / "golden"
            / "economizer_shoulder_season.toml"
        )
        if ok or str(absent) not in errors:
            fail(
                "self-test: omitting economizer_shoulder_season.toml must fail and name "
                f"the missing manifest; stderr:\n{errors}"
            )
            return False

        unregistered = base / "unregistered"
        _write_fixture(
            unregistered,
            "## Numeric changes\n\nRe-captured: `full_year_hourly`.\n",
            ("full_year_hourly", "mystery_golden"),
        )
        ok, errors = check_quietly(unregistered)
        stray = unregistered / "tests" / "fixtures" / "golden" / "mystery_golden.toml"
        if ok or str(stray) not in errors:
            fail(
                "self-test: an unrecognized bare-named manifest must fail closed "
                f"and name it; stderr:\n{errors}"
            )
            return False

        unlisted = base / "unlisted"
        _write_fixture(
            unlisted,
            "## Numeric changes\n\nRe-captured: `full_year_hourly`.\n",
            ("full_year_hourly", "new_case_900s"),
        )
        ok, errors = check_quietly(unlisted)
        stray = unlisted / "tests" / "fixtures" / "golden" / "new_case_900s.toml"
        if ok or str(stray) not in errors:
            fail(
                "self-test: a recognized manifest omitted from the ledger must fail "
                f"and name it; stderr:\n{errors}"
            )
            return False

        bounded = base / "bounded"
        _write_fixture(
            bounded,
            "## Numeric changes\n\nRe-captured: `full_year_hourly`.\n\n"
            "## Appendix\n\nAn unrelated note mentions `not_a_golden_900s`.\n",
            ("full_year_hourly",),
        )
        ok, errors = check_quietly(bounded)
        if not ok:
            fail(
                "self-test: a token after the next heading must be ignored; "
                f"stderr:\n{errors}"
            )
            return False

    print(
        "OK: self-test passed (bare names are checked, missing, unrecognized, and "
        "unlisted manifests fail, and later sections are ignored)"
    )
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
