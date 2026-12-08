"""The numeric-change ledger check against the repository and synthetic fixtures.

scripts/check_numeric_changes.py verifies that every golden manifest named in
docs/python.md's ``## Numeric changes`` section exists under
``tests/fixtures/golden/`` and that every manifest there is recognized by the
ledger grammar. These tests pin the repository ledger, bare-named golden
manifests, unrecognized manifests, section-boundary scoping, and inline-code
parsing.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path
from types import ModuleType

import pytest

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SCRIPT = _REPO_ROOT / "scripts" / "check_numeric_changes.py"
_SPEC = importlib.util.spec_from_file_location("check_numeric_changes", _SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
check_numeric_changes: ModuleType = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(check_numeric_changes)


def _write_tree(root: Path, docs_text: str, manifests: tuple[str, ...]) -> None:
    (root / "docs").mkdir(parents=True)
    (root / "docs" / "python.md").write_text(docs_text)
    golden = root / "tests" / "fixtures" / "golden"
    golden.mkdir(parents=True)
    for name in manifests:
        (golden / f"{name}.toml").touch()


def test_repository_numeric_change_ledger_passes(
    capsys: pytest.CaptureFixture[str],
) -> None:
    assert check_numeric_changes.check(_REPO_ROOT) is True
    captured = capsys.readouterr()
    assert "OK:" in captured.out


def test_missing_bare_named_golden_fails_the_check(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    root = tmp_path / "missing-bare-golden"
    _write_tree(
        root,
        "## Numeric changes\n\n"
        "Re-captured: `full_year_hourly` and `economizer_shoulder_season`.\n",
        manifests=("full_year_hourly",),
    )

    assert check_numeric_changes.check(root) is False
    captured = capsys.readouterr()
    assert "economizer_shoulder_season.toml" in captured.err


def test_unrecognized_bare_named_manifest_fails_the_check(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    root = tmp_path / "unrecognized-manifest"
    _write_tree(
        root,
        "## Numeric changes\n\nRe-captured: `full_year_hourly`.\n",
        manifests=("full_year_hourly", "mystery_golden"),
    )

    assert check_numeric_changes.check(root) is False
    captured = capsys.readouterr()
    assert "mystery_golden.toml" in captured.err


def test_missing_and_unrecognized_manifests_are_reported_together(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    root = tmp_path / "combined-manifest-failures"
    _write_tree(
        root,
        "## Numeric changes\n\n"
        "Re-captured: `full_year_hourly` and `economizer_shoulder_season`.\n",
        manifests=("full_year_hourly", "mystery_golden"),
    )

    assert check_numeric_changes.check(root) is False
    captured = capsys.readouterr()
    assert "economizer_shoulder_season.toml" in captured.err
    assert "mystery_golden.toml" in captured.err


def test_tokens_after_following_heading_are_ignored(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    root = tmp_path / "bounded-section"
    _write_tree(
        root,
        "## Numeric changes\n\n"
        "Re-captured: `full_year_hourly`.\n\n"
        "## Appendix\n\n"
        "An unrelated note mentions `not_a_golden_900s`.\n",
        manifests=("full_year_hourly",),
    )

    assert check_numeric_changes.check(root) is True
    captured = capsys.readouterr()
    assert captured.err == ""


def test_prose_between_inline_code_spans_is_not_a_golden(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    root = tmp_path / "prose-between-spans"
    # ``foo_900s`` is plain prose between two inline code spans; only the
    # backtick-quoted names are golden references.
    _write_tree(
        root,
        "## Numeric changes\n\n"
        "Re-captured: `full_year_hourly` foo_900s `consumer_shape_900s`.\n",
        manifests=("full_year_hourly", "consumer_shape_900s"),
    )

    assert check_numeric_changes.check(root) is True
    captured = capsys.readouterr()
    assert captured.err == ""
