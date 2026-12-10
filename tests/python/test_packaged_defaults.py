"""The defaults surface: a caller without an explicit ``defaults`` path
gets the defaults tree shipped inside the package, never a
working-directory guess; an explicit path overrides it. The wheel's own
packaging pin is the Rust test ``wheel_carries_defaults_inside_the_package``
(``crates/hares-python/tests/packaged_defaults.rs``, ignored by default:
it runs a release wheel build)."""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER


def _build_dwelling(**kw):
    import hares

    config = hares.SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=86400,
        time_res=3600,
        warmup=None,
    )
    return hares.Dwelling.from_hpxml(
        hpxml=HPXML,
        schedule=SCHEDULE,
        weather=WEATHER,
        config=config,
        **kw,
    )


def test_python_default_defaults_are_the_packaged_tree(tmp_path, monkeypatch):
    import hares

    # Run from a temporary working directory: the packaged resolution may
    # not depend on where the caller started (the entry's rule). The repo
    # tree's own `defaults` must not be resolvable from here.
    monkeypatch.chdir(tmp_path)
    assert not (Path.cwd() / "defaults").exists(), "the probe needs a clean working directory"

    packaged = hares.defaults_dir()
    assert Path(packaged).is_dir(), (
        "the packaged defaults directory exists in the installed package"
    )
    assert Path(packaged).is_absolute(), "the packaged defaults directory resolves absolutely"

    default_dwelling = _build_dwelling()
    explicit_dwelling = _build_dwelling(defaults=str(HARES_DEFAULTS))
    default_dwelling.initialize()
    explicit_dwelling.initialize()
    default_result = default_dwelling.simulate()
    explicit_result = explicit_dwelling.simulate()
    default_inputs = default_result.provenance.inputs
    explicit_inputs = explicit_result.provenance.inputs
    assert default_inputs is not None and explicit_inputs is not None
    assert (
        default_inputs["defaults_files_sha256"] == explicit_inputs["defaults_files_sha256"]
    ), "the packaged default's defaults digest equals the explicit path's"
    assert default_inputs["defaults_files_sha256"], "the defaults digest is recorded"


@pytest.mark.parametrize("chained", [False, True], ids=["constructor", "chained"])
def test_multiple_envelope_file_replacements_preserve_the_first_overlay(chained: bool):
    """Two envelope CSV replacements must compose instead of the second
    group reload discarding the first replacement."""
    import hares

    boundary_path = HARES_DEFAULTS / "envelope/Envelope Boundary Types.csv"
    material_path = HARES_DEFAULTS / "envelope/Envelope Materials.csv"
    original_layer = (
        "Interior Wall,Standard,,,,GYPSUM BOARD REV,0.0127,0.16,801,,"
        "0.07923,8.51861898,,837.4"
    )
    replacement_layer = original_layer.replace("8.51861898", "9.0")
    material_text = material_path.read_text()
    assert original_layer in material_text, "the interior face's material row exists"
    files = {
        "envelope/Envelope Boundary Types.csv": (
            boundary_path.read_text() + "Interior Wall,Standard,,,,overlay,3.0\n"
        ),
        "envelope/Envelope Materials.csv": material_text.replace(
            original_layer, replacement_layer, 1
        ),
    }
    if chained:
        defaults = hares.ParsedDefaults(str(HARES_DEFAULTS))
        for path, content in files.items():
            defaults = defaults.with_file(path, content)
    else:
        defaults = hares.ParsedDefaults(str(HARES_DEFAULTS), files=files)

    model = _build_dwelling(defaults=defaults).resolved_model()

    interior = next(b for b in model["boundaries"] if b["id"] == "interior_wall")
    assert interior["lut"]["row"]["assembly_r_value_m2_k_w"] == 3.0
    assert interior["layers"][-1]["c_j_m2k"] == 9000.0


def test_an_explicit_defaults_path_overrides_the_packaged_tree(tmp_path):
    """An explicit path that does not exist is a construction error even
    though the packaged tree is available: the explicit path wins."""
    with pytest.raises(Exception, match="defaults load failed"):
        _build_dwelling(defaults=str(tmp_path / "no-such-defaults"))
