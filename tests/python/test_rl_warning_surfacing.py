"""Warning-surfacing contract tests for the RL step paths.

The Rust ``batch_step`` entrypoint (covered in test_gym_batch_step.py) drains
``Dwelling.take_warnings()`` into ``info["warning_count"]`` (int, always
present) and ``info["warnings"]`` (list[str], only when non-zero). These tests
pin that contract onto ``VecDwellingGymEnv.step``, which runs on the extension's
batch entrypoints (the precompiled action-plan path or legacy ``batch_step``), and onto
``DwellingGymEnv.step``, which drives one dwelling from Python.

``VecDwellingGymEnv`` imports without gymnasium (numpy only), so its tests run
everywhere. ``DwellingGymEnv`` requires gymnasium at construction time and its
tests skip where that optional dependency is absent.
"""

from __future__ import annotations

from datetime import timedelta
from pathlib import Path

import numpy as np
import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER, make_dwelling

import hares.rl.vec_env as vec_env_module
from hares.rl.vec_env import VecDwellingGymEnv

_OBS_FIELDS = ["total_power_w", "outdoor_temp"]

# heat_c = 21 degC is a valid setpoint: the clean-step baseline.
_CLEAN_ACTION_CONFIG = {"Gas Furnace": ["heat_c"]}
# cool_c = 70 degC is inside the gym clip range (-50, 80) but outside
# ControlSignal numeric bounds ([0, 60] degC), so it passes the queue-time
# capability check and is rejected by Equipment::apply_control during
# dispatch — the silent-warning path these tests guard.
_REJECTED_ACTION_CONFIG = {"Gas Furnace": ["cool_c"]}


def test_rl_package_imports_without_gymnasium() -> None:
    """The optional dependency is absent, not merely unused by the caller."""
    import subprocess
    import sys

    result = subprocess.run(
        [
            sys.executable,
            "-c",
            """
import sys
sys.modules["gymnasium"] = None
import hares.rl as rl
import hares.rl.gym_env as gym_env
import hares.rl.vec_env as vec_env
assert rl.DwellingGymEnv is gym_env.DwellingGymEnv
assert rl.VecDwellingGymEnv is vec_env.VecDwellingGymEnv
""",
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )

    assert result.returncode == 0, result.stderr


def test_vec_env_constructs_with_fallback_spaces_without_gymnasium() -> None:
    """VecDwellingGymEnv constructs and steps without gymnasium, exposing the
    dict fallback on both batched and single_* space attributes."""
    import subprocess
    import sys

    script = """
import sys
from datetime import timedelta

sys.modules["gymnasium"] = None

import numpy as np

from hares._hares import Dwelling as PyDwelling
from hares._hares import SimulationConfig
from hares.rl.vec_env import VecDwellingGymEnv

hpxml, schedule, weather, defaults = sys.argv[1:5]
dwelling = PyDwelling.from_hpxml(
    hpxml=hpxml,
    schedule=schedule,
    weather=weather,
    defaults=defaults,
    config=SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=600,
        time_res=60,
        master_seed=0,
    ),
)
env = VecDwellingGymEnv(
    dwellings=[dwelling],
    observation_fields=["total_power_w", "outdoor_temp"],
    action_space_config={"Gas Furnace": ["heat_c"]},
    reward_fn=lambda ctx: -ctx["total_power_w"],
    episode_length=timedelta(minutes=5),
)

assert isinstance(env.observation_space, dict)
assert env.observation_space == {"shape": (2,), "dtype": np.float64}
assert env.single_observation_space is env.observation_space

assert isinstance(env.action_space, dict)
assert env.action_space["shape"] == (1,)
assert env.action_space["dtype"] is np.float64
assert isinstance(env.action_space["low"], np.ndarray)
assert isinstance(env.action_space["high"], np.ndarray)
assert env.action_space["low"].shape == (1,)
assert env.action_space["high"].shape == (1,)
assert env.single_action_space is env.action_space

obs, infos = env.reset(seed=0)
assert obs.shape == (1, 2)
assert len(infos) == 1
step_obs, rewards, dones, truncs, step_infos = env.step(
    np.full((1, 1), 21.0, dtype=np.float64)
)
assert step_obs.shape == (1, 2)
assert rewards.shape == (1,)
assert dones.shape == (1,)
assert truncs.shape == (1,)
assert len(step_infos) == 1
env.close()
assert env.closed
"""

    result = subprocess.run(
        [
            sys.executable,
            "-c",
            script,
            HPXML,
            SCHEDULE,
            WEATHER,
            str(HARES_DEFAULTS),
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )

    assert result.returncode == 0, result.stderr


# ---------------------------------------------------------------------------
# VecDwellingGymEnv -- the extension's batch_step
# ---------------------------------------------------------------------------


def _make_vec_env(action_config: dict[str, list[str]]) -> tuple[VecDwellingGymEnv, list]:
    dwellings = [make_dwelling(duration_s=600)]
    # The fixture's construction notice (base.xml's Foundation Wall R9
    # envelope LUT miss) is not a step's warning.
    for dwelling in dwellings:
        dwelling.take_warnings()
    env = VecDwellingGymEnv(
        dwellings=dwellings,
        observation_fields=_OBS_FIELDS,
        action_space_config=action_config,
        reward_fn=lambda ctx: -ctx["total_power_w"],
        episode_length=timedelta(minutes=5),
    )
    return env, dwellings


def test_vec_rust_path_preserves_warning_count_key():
    """The extension's batch_step plumbs warning_count through
    VecDwellingGymEnv infos."""
    assert vec_env_module.rust_batch_step is not None, (
        "the extension registers batch_step; without it the module does not import"
    )
    env, _ = _make_vec_env(_CLEAN_ACTION_CONFIG)

    _, _, _, _, infos = env.step(np.full((1, 1), 21.0, dtype=np.float64))

    info = infos[0]
    assert info["warning_count"] == 0
    assert "warnings" not in info


@pytest.mark.parametrize(
    ("missing_symbols", "expected_match"),
    [
        ({"batch_step"}, "batch_step"),
        ({"ActionPlan", "batch_step_with_plan"}, "ActionPlan|batch_step_with_plan"),
    ],
    ids=["legacy-entrypoint-only", "mixed-version-extension"],
)
def test_vec_env_refuses_to_import_without_the_extension_entrypoint(
    monkeypatch: pytest.MonkeyPatch,
    missing_symbols: set[str],
    expected_match: str,
):
    """Missing required extension symbols are an import error, not a silent
    Python fallback: an extension missing ``batch_step``, or a mixed-version
    extension that carries ``batch_step`` without ``ActionPlan`` and
    ``batch_step_with_plan``, fails closed at import."""
    import importlib
    import importlib.util
    import sys
    import types

    from hares import _hares as real_extension

    stub = types.ModuleType("hares._hares")
    for name in dir(real_extension):
        if name not in missing_symbols and not name.startswith("__"):
            setattr(stub, name, getattr(real_extension, name))

    real_module = importlib.import_module("hares.rl.vec_env")
    module_file = real_module.__file__
    assert module_file is not None, "the vec env module is loaded from a file"
    spec = importlib.util.spec_from_file_location(
        "hares.rl.vec_env_without_entrypoint",
        Path(module_file),
    )
    assert spec is not None and spec.loader is not None
    loaded = importlib.util.module_from_spec(spec)

    monkeypatch.setitem(sys.modules, "hares._hares", stub)
    with pytest.raises(ImportError, match=expected_match):
        spec.loader.exec_module(loaded)


def test_vec_step_paths_surface_the_same_rejected_control_warnings(
    monkeypatch: pytest.MonkeyPatch,
):
    """A dispatch-time rejection has the same observations, rewards,
    termination flags and complete info rows on the fast, legacy and
    pure-Python paths, including the warning list and episode seed."""
    from hares._hares import batch_step as extension_batch_step

    def run_step():
        env, _dwellings = _make_vec_env(_REJECTED_ACTION_CONFIG)
        env.reset(seed=42)
        obs, rewards, dones, truncs, infos = env.step(
            np.full((1, 1), 70.0, dtype=np.float64)
        )
        return (
            obs.tobytes(),
            rewards.tobytes(),
            dones.tobytes(),
            truncs.tobytes(),
            infos,
        )

    fast = run_step()

    def legacy(*args):
        return extension_batch_step(*args)

    monkeypatch.setattr(vec_env_module, "rust_batch_step", legacy)
    legacy_output = run_step()
    monkeypatch.setattr(vec_env_module, "rust_batch_step", None)
    python_output = run_step()

    assert fast == legacy_output == python_output
    info = fast[4][0]
    assert info["warning_count"] >= 1
    assert any("control apply failed" in warning for warning in info["warnings"])
    assert info["seed"] == 42


# ---------------------------------------------------------------------------
# DwellingGymEnv — requires gymnasium (skips where absent)
# ---------------------------------------------------------------------------


def _make_gym_env(action_config: dict[str, list[str]]):
    pytest.importorskip("gymnasium")
    from hares._hares import SimulationConfig
    from hares.rl.gym_env import DwellingGymEnv, GymDwellingConfig

    return DwellingGymEnv(
        config=GymDwellingConfig(
            hpxml=HPXML,
            schedule=SCHEDULE,
            weather=WEATHER,
            defaults=str(HARES_DEFAULTS),
            sim_config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=60,
            ),
        ),
        observation_fields=_OBS_FIELDS,
        action_space_config=action_config,
        reward_fn=lambda ctx: -ctx["total_power_w"],
        episode_length=timedelta(minutes=5),
    )


def test_gym_env_clean_step_reports_zero_warnings():
    """A clean DwellingGymEnv step surfaces warning_count == 0, no list. The
    fixture's one construction notice (base.xml's Foundation Wall R9 envelope
    LUT miss) is drained on the first step; base.xml declares
    ShieldingofHome, so there is no shielding notice. The exact first-step
    set is pinned so any new warning trips the test."""
    env = _make_gym_env(_CLEAN_ACTION_CONFIG)
    env.reset(seed=42)
    _, _, _, _, first = env.step(np.array([21.0], dtype=np.float64))
    assert first["warning_count"] == 1
    warnings = first.get("warnings", [])
    assert len(warnings) == 1, (
        f"exactly the fixture's one construction notice, got {warnings!r}"
    )
    assert warnings[0].startswith("envelope: envelope_lut.unmatched_filter:")
    assert "'FoundationWall1'" in warnings[0]
    assert "'R9'" in warnings[0]

    _, _, _, _, info = env.step(np.array([21.0], dtype=np.float64))

    assert info["warning_count"] == 0
    assert "warnings" not in info


def test_gym_env_surfaces_rejected_control_signal():
    """A dispatch-time control rejection shows up in DwellingGymEnv step info,
    and the messages are drained exactly once."""
    env = _make_gym_env(_REJECTED_ACTION_CONFIG)
    env.reset(seed=42)

    _, _, _, _, info = env.step(np.array([70.0], dtype=np.float64))

    assert info["warning_count"] >= 1
    assert any("control apply failed" in w for w in info["warnings"])
    assert any("Gas Furnace" in w for w in info["warnings"])
    # The messages were drained into info — a subsequent poll is empty.
    assert env._dwelling.take_warnings() == []
