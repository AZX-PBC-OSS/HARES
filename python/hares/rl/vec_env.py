"""Vectorized Gymnasium environment for fleet-level RL."""

from __future__ import annotations

import logging
import math
import multiprocessing
import secrets
import warnings
from collections.abc import Callable, Mapping, Sequence
from datetime import timedelta
from typing import TYPE_CHECKING, Any, TypedDict

import numpy as np

# Import the legacy batch_step entrypoint first so an extension missing it
# fails immediately on batch_step; a mixed-version extension that carries
# batch_step without ActionPlan or batch_step_with_plan fails closed on the
# missing precompiled-plan symbol below.
from hares._hares import batch_step as _extension_batch_step

# isort: split
from hares._hares import ActionPlan, clip_action
from hares._hares import Dwelling as PyDwelling
from hares._hares import batch_step_with_plan as _extension_batch_step_with_plan

from .gym_env import (
    RewardContext,
    action_bounds,
    build_control_signal,
    drain_step_warnings,
    field_bounds,
    observation_field_bounds,
    sorted_action_layout,
    validate_discrete_action,
    validate_episode_length,
    validate_reward_fn,
    validated_auto_reset,
    validated_bounds_overrides,
    validated_observation_fields,
    validated_reset_seed,
    validated_seed_sequence,
)

try:
    from gymnasium import spaces
    from gymnasium.vector import VectorEnv as _VectorEnvBaseRuntime
except ImportError:  # pragma: no cover - optional dependency
    spaces = None
    _VectorEnvBaseRuntime = object

if TYPE_CHECKING:
    # The checker sees the real base class, parameterized by the env's
    # types (the observations, rewards and actions are float64 ndarrays);
    # at runtime the guarded import above decides.
    from gymnasium.spaces import Space as _GymSpace
    from gymnasium.vector import VectorEnv as _GymVectorEnv

    _VectorEnvBase = _GymVectorEnv[np.ndarray, np.ndarray, np.ndarray]
else:
    _VectorEnvBase = _VectorEnvBaseRuntime

# The Gymnasium presence: the base class is the real VectorEnv only when
# Gymnasium is installed (the fallback keeps the importable surface).
_HAS_VECTOR_BASE = _VectorEnvBaseRuntime is not object

if TYPE_CHECKING:
    from hares._hares_types import StepResult

__all__ = [
    "FallbackActionSpace",
    "FallbackObservationSpace",
    "RewardContext",
    "VecDwellingGymEnv",
    "action_bounds",
    "build_control_signal",
    "drain_step_warnings",
    "field_bounds",
    "observation_field_bounds",
    "rust_batch_step",
    "sorted_action_layout",
]


class FallbackObservationSpace(TypedDict):
    """Dict stand-in for ``observation_space`` when ``gymnasium`` is absent."""

    shape: tuple[int]
    dtype: type[np.float64]


class FallbackActionSpace(TypedDict):
    """Dict stand-in for ``action_space`` when ``gymnasium`` is absent."""

    shape: tuple[int]
    dtype: type[np.float64]
    low: np.ndarray
    high: np.ndarray

# The extension's batch entrypoint, held as an Optional module global so
# step() has two branches to serve and a caller can force the pure-Python
# one. The extension always registers it (a module without it fails to
# import), so this never reads None unless forced.
rust_batch_step: Callable[..., list[dict[str, Any]]] | None = _extension_batch_step

_warned_initial_nan: bool = False


def _configures_clamp_limit(dwelling: PyDwelling) -> bool:
    """Whether the dwelling's run health escalates clamped actions: the
    precompiled action-plan path's per-dwelling precondition, decided once at
    construction. A dwelling without a usable config (the time_res fallback's
    own case) configures none."""
    try:
        return dwelling.config().health_policy.max_clamped_actions is not None
    except AttributeError:  # a dwelling-like without config() has no clamp limit
        return False


def _reward_context(step_data: StepResult, dwelling: PyDwelling) -> RewardContext:
    """The ``RewardContext`` both step paths reward on: the step dict and the
    dwelling's post-step telemetry, built once so the batch path and a single
    dwelling's step hand ``reward_fn`` identical contexts."""
    telemetry = dwelling.telemetry()
    return RewardContext(
        step=step_data,
        telemetry_zone=telemetry.zone(),
        telemetry_equipment=telemetry.equipment(),
        total_power_w=float(telemetry.total_power_w),
    )


def _default_reward(step_data: StepResult) -> float:
    """The default reward, the single env's: minus the step's net electric
    power in kW, converted once from the step dict's watts."""
    return -float(step_data["net_electric_power_w"]) / 1000.0


def _python_step_row(
    dwelling: PyDwelling,
    plan: Any,
    obs_row: np.ndarray,
) -> tuple[StepResult | None, bool, dict[str, Any]]:
    """Step and observe one dwelling with the batch row's failure
    contract: a step failure keeps its last observation and carries no
    step dict; an observation failure ends the row with NaNs. Every
    ``Exception`` raised during step or observation becomes row data,
    matching the native batch paths: ``info["error_msg"]`` carries the
    engine's contextual error text and ``info["step_exception"]`` carries
    the raised exception object (including a custom equipment's own
    exception and traceback). ``KeyboardInterrupt`` and ``SystemExit`` are
    ``BaseException``s, not ``Exception``s, and propagate out instead of
    ending the environment."""
    step_data: StepResult | None = None
    step_exception: Exception | None = None
    try:
        step_data = dwelling.step()
    except Exception as exc:  # noqa: BLE001 - every engine and model failure is row data, never a BaseException
        step_exception = exc

    fatal = dwelling.dwelling_fatal
    if fatal:
        warning_count = 0
        warning_messages: list[str] = []
    else:
        warning_count, warning_messages = drain_step_warnings(dwelling)

    observation_exception: Exception | None = None
    try:
        dwelling.observe_into(plan, obs_row)
    except Exception as exc:  # noqa: BLE001 - every engine failure is row data, never a BaseException
        obs_row.fill(np.nan)
        observation_exception = exc

    info: dict[str, Any] = {"step": step_data, "warning_count": warning_count}
    if warning_messages:
        info["warnings"] = warning_messages
    if step_exception is not None:
        info["error"] = 1.0
        engine_msg = getattr(dwelling, "_last_step_error_msg", None)
        info["error_msg"] = (
            engine_msg if isinstance(engine_msg, str) else str(step_exception)
        )
        info["step_exception"] = step_exception
        if fatal:
            info["dwelling_fatal"] = 1.0
        if observation_exception is not None:
            info["observation_error"] = 1.0
    elif observation_exception is not None:
        info["observation_error"] = 1.0
        info["error_msg"] = str(observation_exception)
        info["step_exception"] = observation_exception
    return (
        step_data,
        step_exception is not None or observation_exception is not None,
        info,
    )


class VecDwellingGymEnv(_VectorEnvBase):
    """The fleet's vector environment, a Gymnasium `VectorEnv` when
    Gymnasium is installed: the standard vector wrappers accept it, the
    per-env spaces ride `single_observation_space` /
    `single_action_space` (the fleet steps one shared space), and the
    base's `close` bookkeeping drives `close_extras`. When Gymnasium is
    absent, all four space attributes carry the dict stand-ins
    (`FallbackObservationSpace` / `FallbackActionSpace`) with the same
    shared-space contract.

    Every step dispatches through the extension's precompiled action-plan path
    (`batch_step_with_plan`, the `ActionPlan` built in the constructor)
    when the plan's preconditions hold: the module's `rust_batch_step`
    entrypoint is unmodified, every dwelling handle is unique, no dwelling
    configures `health_policy.max_clamped_actions`, and no other thread
    mutates a dwelling for the duration of `step()`. Outside those
    preconditions the step routes through legacy `batch_step`, the
    compatibility path (or the pure-Python fallback when the extension
    entrypoint is absent entirely); the three paths publish the same
    observations, rewards, dones, truncs and infos.
    """

    num_envs: int
    closed: bool
    # Documented optional-dependency union: without Gymnasium, the space
    # attributes carry typed dict stand-ins rather than Gymnasium Spaces.
    observation_space: _GymSpace[np.ndarray] | FallbackObservationSpace
    action_space: _GymSpace[np.ndarray] | FallbackActionSpace
    single_observation_space: _GymSpace[np.ndarray] | FallbackObservationSpace
    single_action_space: _GymSpace[np.ndarray] | FallbackActionSpace

    def __init__(
        self,
        dwellings: Sequence[PyDwelling],
        observation_fields: Sequence[str],
        action_space_config: Mapping[str, Sequence[str]],
        reward_fn: Callable[[RewardContext], float] | None,
        episode_length: timedelta,
        time_res_s: float | None = None,
        field_bounds_overrides: Mapping[str, tuple[float, float]] | None = None,
        copy: bool = True,
        auto_reset: object = False,
        seed_sequence: object = None,
    ) -> None:
        """The reward contract is the single env's: a callable over the
        ``RewardContext`` or ``None`` for the default (minus the step's
        net electric power in kW, converted once from the context's
        watts), the same default and the same unit on both step paths, so
        one fixture's two paths reward bitwise equally."""
        self._observation_fields = validated_observation_fields(observation_fields)
        validate_reward_fn(reward_fn)
        validate_episode_length(episode_length)
        validated_bounds_overrides(field_bounds_overrides, self._observation_fields)
        self._reward_fn = reward_fn
        self._auto_reset = validated_auto_reset(auto_reset)
        seed_sequence = validated_seed_sequence(seed_sequence)

        start_method = multiprocessing.get_start_method(allow_none=True)
        if start_method == "fork":
            raise RuntimeError(
                "VecDwellingGymEnv does not support multiprocessing start method "
                "'fork' because fork + Rayon can deadlock. "
                "Use DummyVecEnv or a non-fork start method."
            )

        self._dwellings = list(dwellings)
        if not self._dwellings:
            raise ValueError("dwellings must not be empty")

        for dwelling in self._dwellings:
            dwelling.initialize()

        self._initial_snapshots = [bytes(dwelling.save_state()) for dwelling in self._dwellings]
        self.num_envs = len(self._dwellings)
        # The two lifecycle arguments: `auto_reset` resets an env whose
        # episode ended alone at the step's end (see step()), and
        # `seed_sequence` is the caller SeedSequence the per-env episode
        # seeds derive from -- one child per env, each of the env's
        # episodes drawing its seed from its child's next spawn, so the
        # seeds are deterministic in (caller SeedSequence, env index,
        # episode count) and independent across envs. `None` draws each
        # episode's seed from OS entropy instead, like reset(seed=None).
        self._seed_children: list[np.random.SeedSequence] | None = (
            list(seed_sequence.spawn(self.num_envs))
            if seed_sequence is not None
            else None
        )
        # Each env's current episode's applied seed, reported on every
        # info row: an unmasked env keeps its running episode's seed, so
        # the report is the seed the env's steps actually run under.
        self._applied_seeds: list[int | None] = [None] * self.num_envs

        # The frozen observation plans, one per dwelling, built at reset()
        # against the built dwelling (lazily here for a step before any
        # reset). Every step reads its observation through the plan into
        # the buffer below, in place: no per-row lists and no Python
        # object per field.
        self._plans: list[Any] | None = None
        # The batch's observation buffer, owned by this environment: the
        # extension fills each environment's row in place through its
        # buffer protocol.
        self._obs_buffer = np.empty(
            (self.num_envs, len(self._observation_fields)), dtype=np.float64
        )
        # step() returns a copy of the buffer by default, so an observation
        # a caller keeps across steps is never overwritten; copy=False
        # returns the buffer itself, overwritten by the next step() or
        # reset(), for callers that consume each observation before
        # stepping again (Gymnasium's SyncVectorEnv(copy=...) has the same
        # contract).
        self._copy = copy
        # The Gymnasium VectorEnv's bookkeeping flag: `close()` sets it
        # once and a second close reads it short.
        self.closed = False

        self._action_layout, self._signal_type_by_equipment = sorted_action_layout(
            action_space_config
        )
        action_low: list[float] = []
        action_high: list[float] = []
        for equipment, field in self._action_layout:
            per_dwelling = {
                action_bounds(dwelling, equipment, field) for dwelling in self._dwellings
            }
            if len(per_dwelling) != 1:
                raise ValueError(
                    f"{equipment}.{field} has different bounds across the dwellings: "
                    f"{sorted(per_dwelling)}; one action space cannot hold them"
                )
            ((low, high),) = per_dwelling
            action_low.append(low)
            action_high.append(high)
        self._action_bounds = list(zip(action_low, action_high, strict=True))

        # The precompiled action plan: the layout, signal mapping and bounds compiled
        # once (the extension validates the same faults the legacy batch path
        # re-compiles at every step). The three witnesses below are the plan's
        # own originals: step() dispatches through batch_step_with_plan only
        # while each mutable attribute still IS the object the plan was
        # compiled from, so a post-init replacement falls back to the legacy
        # path. The per-dwelling preconditions are decided once too: a
        # repeated handle would be stepped twice under the parallel batch,
        # and a configured max_clamped_actions cannot report its health-policy
        # violation atomically there.
        self._action_plan = ActionPlan(
            self._action_layout, self._signal_type_by_equipment, self._action_bounds
        )
        self._plan_layout = self._action_layout
        self._plan_signal_types = self._signal_type_by_equipment
        self._plan_bounds = self._action_bounds
        self._has_unique_dwellings = (
            len({id(dwelling) for dwelling in self._dwellings}) == self.num_envs
        )
        self._has_clamp_limit = any(
            _configures_clamp_limit(dwelling) for dwelling in self._dwellings
        )

        action_low_arr = np.asarray(action_low, dtype=np.float64)
        action_high_arr = np.asarray(action_high, dtype=np.float64)
        bounds = [
            observation_field_bounds(f) for f in self._observation_fields
        ]
        if field_bounds_overrides:
            for idx, field in enumerate(self._observation_fields):
                override = field_bounds_overrides.get(field)
                if override is not None:
                    bounds[idx] = (float(override[0]), float(override[1]))
        # The bounds are kept directly on the instance so step() needs no
        # gymnastics over the optional Gymnasium space
        # objects (absent when gymnasium is not installed).
        self._action_low = action_low_arr
        self._action_high = action_high_arr
        self._action_dim = len(self._action_layout)
        if spaces is not None:
            obs_low = np.asarray([b[0] for b in bounds], dtype=np.float64)
            obs_high = np.asarray([b[1] for b in bounds], dtype=np.float64)
            self.observation_space = spaces.Box(
                low=obs_low,
                high=obs_high,
                shape=(len(self._observation_fields),),
                dtype=np.float64,
            )
            self.action_space = spaces.Box(
                low=action_low_arr,
                high=action_high_arr,
                shape=(len(self._action_layout),),
                dtype=np.float64,
            )
            # The per-env spaces: the fleet steps one shared observation
            # and action space (the constructor refuses bounds that differ
            # across the dwellings), so the single env's spaces are these.
            self.single_observation_space = self.observation_space
            self.single_action_space = self.action_space
        else:
            # The no-Gymnasium surface keeps its dict-shaped stand-ins
            # and exposes the same shared-space contract on single_*.
            obs_space: FallbackObservationSpace = {
                "shape": (len(self._observation_fields),),
                "dtype": np.float64,
            }
            action_space: FallbackActionSpace = {
                "shape": (len(self._action_layout),),
                "dtype": np.float64,
                "low": action_low_arr,
                "high": action_high_arr,
            }
            # VectorEnv types these as gymnasium.Space; without Gymnasium
            # the runtime base is object and the attributes hold these dicts.
            self.observation_space = obs_space  # pyright: ignore[reportIncompatibleVariableOverride]
            self.action_space = action_space  # pyright: ignore[reportIncompatibleVariableOverride]
            self.single_observation_space = obs_space  # pyright: ignore[reportIncompatibleVariableOverride]
            self.single_action_space = action_space  # pyright: ignore[reportIncompatibleVariableOverride]
        self._observation_bounds: dict[str, tuple[float, float]] = {
            field: (float(low), float(high))
            for field, (low, high) in zip(self._observation_fields, bounds, strict=True)
        }
        # The info entries the observation bounds publish, keyed once here:
        # every step's info rows update from this mapping instead of
        # re-formatting the keys per env per step.
        self._obs_bound_info: dict[str, float] = {}
        for field, (low, high) in self._observation_bounds.items():
            self._obs_bound_info[f"obs_{field}_low"] = float(low)
            self._obs_bound_info[f"obs_{field}_high"] = float(high)
        self._steps_elapsed = np.zeros(self.num_envs, dtype=np.int64)

        _time_res: float
        _fallback: bool = False
        if time_res_s is not None:
            if time_res_s <= 0:
                raise ValueError(
                    f"time_res_s must be positive, got {time_res_s}"
                )
            _time_res = time_res_s
        else:
            try:
                _cfg_time_res = self._dwellings[0].config().time_res
                if _cfg_time_res and _cfg_time_res > 0:
                    _time_res = float(_cfg_time_res)
                else:
                    _time_res = 60.0
                    _fallback = True
            except Exception:  # noqa: BLE001 - a dwelling without a usable config falls back to 60 s
                _time_res = 60.0
                _fallback = True

        if _fallback:
            warnings.warn(
                "Cannot determine time_res_s from dwelling config; falling back to 60.0 s. "
                "Pass time_res_s explicitly to VecDwellingGymEnv or ensure the first "
                "dwelling has a valid sim config.",
                stacklevel=2,
            )

        self._max_steps = int(math.ceil(episode_length.total_seconds() / _time_res))
        self._time_res_s = _time_res
        # Each dwelling's finished run result, `None` until the episode's
        # truncating step finalises the run through ``finish()``.
        self._run_results: list[Any] = [None] * self.num_envs

        _logger = logging.getLogger(__name__)
        _logger.info(
            "VecDwellingGymEnv constructed: _max_steps=%d, time_res_s=%.1f, num_envs=%d",
            self._max_steps,
            _time_res,
            self.num_envs,
        )

    def _build_plans(self) -> None:
        """Freezes one observation plan per dwelling, built at reset against
        the built dwelling. An unknown field fails here, naming it."""
        self._plans = [
            dwelling.observation_plan(self._observation_fields)
            for dwelling in self._dwellings
        ]

    def _env_plans(self) -> list[Any]:
        """The plans, built at the first use if no reset has run yet."""
        if self._plans is None:
            self._build_plans()
        assert self._plans is not None
        return self._plans

    def _next_episode_seed(self, idx: int) -> int:
        """The next episode seed for env ``idx``: the caller SeedSequence's
        child for this env spawns it, so the env's episodes seed
        deterministically and independently of the other envs'; with no
        caller SeedSequence the seed is OS entropy, like
        ``reset(seed=None)``."""
        if self._seed_children is not None:
            child = self._seed_children[idx].spawn(1)[0]
            return int(child.generate_state(1, dtype=np.uint64)[0])
        return secrets.randbits(63)

    def _apply_seed(self, seed: int | np.random.SeedSequence | None, idx: int) -> int:
        """The applied seed for env ``idx``'s reset: an explicit int keeps
        the documented ``seed + env index`` form; ``None`` draws from the
        env's own stream (the caller SeedSequence's child for this env
        when one was given, OS entropy otherwise)."""
        if isinstance(seed, int):
            return int(seed) + idx
        return self._next_episode_seed(idx)

    # The infos slot is the documented divergence from the base class's
    # batch-dict shape: every row is one env's own dict, the shape the
    # extension's info contract publishes.
    def reset(  # pyright: ignore[reportIncompatibleMethodOverride]
        self,
        *,
        seed: object = None,
        options: dict[str, Any] | None = None,
        mask: np.ndarray | None = None,
    ) -> tuple[np.ndarray, list[dict[str, Any]]]:
        """Reset the masked envs (every env by default) and return the batch's
        observations.

        ``seed`` is an integer (the documented ``seed + env index`` form), a
        ``numpy.random.SeedSequence`` (the per-env children re-spawn from it),
        or ``None`` (each env's own stream, OS entropy when the constructor
        received no ``seed_sequence``). Any other type is refused naming it.
        An unmasked env's state, clock, RNG and applied episode seed are left
        untouched.
        """
        del options
        seed = validated_reset_seed(seed)
        if mask is None:
            mask = np.ones(self.num_envs, dtype=bool)
        else:
            mask = np.asarray(mask, dtype=bool)
            if mask.shape != (self.num_envs,):
                raise ValueError(
                    f"mask must hold one bool per env, shape {(self.num_envs,)}, got {mask.shape}"
                )
        if isinstance(seed, np.random.SeedSequence):
            # The caller's SeedSequence (re)spawns this environment's
            # per-env children: the envs' episode seeds derive from it
            # from this reset on.
            self._seed_children = list(seed.spawn(self.num_envs))
        for idx, dwelling in enumerate(self._dwellings):
            if not mask[idx]:
                continue
            applied = self._apply_seed(seed, idx)
            dwelling.restore_state(self._initial_snapshots[idx], applied)
            # The reset restores the warmed-up state and reseeds the
            # streams, without rebuilding: the snapshot's converged
            # initial condition is kept, the episode's random streams are
            # the seed's, and no warm-up runs again. The explicit full
            # rebuild is `reset_with_seed`, which this path does not call.
            # The mask leaves the unmasked envs' state, clock and RNG
            # untouched: their next step is bitwise the run's own.
            self._applied_seeds[idx] = applied
        self._steps_elapsed = np.where(mask, 0, self._steps_elapsed)
        self._run_results = [
            None if mask[idx] else self._run_results[idx] for idx in range(self.num_envs)
        ]

        # The plans are frozen at reset; the initial observation is read
        # through them into the buffer, then returned as a fresh copy.
        self._build_plans()
        plans = self._env_plans()
        for idx, dwelling in enumerate(self._dwellings):
            dwelling.observe_into(plans[idx], self._obs_buffer[idx])
        obs = self._obs_buffer.copy()

        row_has_nan = ~np.all(np.isfinite(obs), axis=1)
        global _warned_initial_nan
        if np.any(row_has_nan) and not _warned_initial_nan:
            _warned_initial_nan = True
            warnings.warn(
                "Initial observation contains NaN for uninitialized fields "
                "— replace with 0.0 or mask before training.",
                stacklevel=2,
            )

        infos: list[dict[str, Any]] = [
            {"seed": self._applied_seeds[idx]} for idx in range(self.num_envs)
        ]
        for idx in range(self.num_envs):
            infos[idx]["initial_observation_mask"] = ~np.isfinite(obs[idx])
        return obs.astype(np.float64, copy=False), infos

    def _reward_for(self, step_data: StepResult, dwelling: PyDwelling) -> float:
        """The step's reward: the caller's callable over the context, or
        the default (minus the net power in kW) when no callable was
        given. The telemetry dicts are built only for a callable that
        reads them, the same economy the single env's step keeps."""
        if self._reward_fn is None:
            return _default_reward(step_data)
        return float(self._reward_fn(_reward_context(step_data, dwelling)))

    def _prepare_actions(
        self, dwelling: PyDwelling, action: np.ndarray
    ) -> list[tuple[str, Any]]:
        """Validate one dwelling's action row without changing the
        dwelling: the same finite screen and per-column clip the extension
        applies, and the same queue-time acceptance check each signal must
        pass. Returns the signals to dispatch once every environment's row
        is accepted, so a refused row in one environment leaves every
        dwelling untouched, the ``batch_step`` contract."""
        raw = [float(value) for value in action]
        for index, (equipment, field) in enumerate(self._action_layout):
            if not math.isfinite(raw[index]):
                raise ValueError(
                    f"action value at index {index} for {equipment}.{field} "
                    f"is not finite: {raw[index]}"
                )
            validate_discrete_action(
                self._signal_type_by_equipment[equipment], field, raw[index]
            )
        clipped = np.clip(action, self._action_low, self._action_high)
        action_values: dict[str, dict[str, float]] = {}
        for (equipment, field), value in zip(self._action_layout, clipped, strict=True):
            action_values.setdefault(equipment, {})[field] = float(value)
        signals: list[tuple[str, Any]] = []
        for equipment in sorted(action_values):
            signal = build_control_signal(
                self._signal_type_by_equipment[equipment],
                action_values[equipment],
            )
            # Queue-time acceptance: the same ValueError refusal the native
            # batch paths raise, before any signal reaches any equipment.
            try:
                dwelling.check_control(equipment, signal)
            except ValueError:
                raise
            except Exception as exc:
                raise ValueError(str(exc)) from exc
            signals.append((equipment, signal))
        return signals

    def _apply_actions(
        self, dwelling: PyDwelling, action: np.ndarray, signals: list[tuple[str, Any]]
    ) -> None:
        """One dwelling's prepared action row through the batch path's own
        counted clip: the extension's ``clip_action`` records the clamp
        count on the acting dwelling's run health in every build, then the
        signals the pre-pass already accepted dispatch by sorted name."""
        clip_action(dwelling, [float(value) for value in action], self._action_layout)
        for equipment, signal in signals:
            dwelling.apply_control(equipment, signal)

    def _fast_path_ready(self) -> bool:
        """Whether this step may run the extension's precompiled plan: the
        module's `batch_step` import is unmodified, the per-dwelling
        preconditions decided at construction still hold, and every
        identity witness still IS the object the plan was compiled from
        (a post-init replacement routes the step through the legacy path)."""
        return (
            rust_batch_step is _extension_batch_step
            and self._has_unique_dwellings
            and not self._has_clamp_limit
            and self._action_layout is self._plan_layout
            and self._signal_type_by_equipment is self._plan_signal_types
            and self._action_bounds is self._plan_bounds
        )

    # The infos slot is the documented divergence from the base class's
    # batch-dict shape: every row is one env's own dict, the shape the
    # extension's info contract publishes.
    def step(  # pyright: ignore[reportIncompatibleMethodOverride]
        self, actions: np.ndarray
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray, list[dict[str, Any]]]:
        """Advance every dwelling one timestep.

        ``actions`` is the ``(n_envs, n_actions)`` float64 array, passed to
        the extension as its own C-contiguous buffer: read in place, one
        row per dwelling, like the observation write.

        Each entry of ``infos`` carries the same shape on both step paths:
        ``"step"`` (the step dict the reward reads, ``None`` when that
        dwelling's step failed), ``"warning_count"`` (int, always
        present) and ``"warnings"`` (list[str], present only when the count
        is non-zero, the warnings drained from that dwelling during the
        step, e.g. control signals rejected at dispatch time). Both step
        paths clip actions through the same counted clip and run the same
        queue-time acceptance check, and both reward per environment: the
        caller's ``reward_fn`` over the same ``RewardContext`` built from
        the step dict and the dwelling's telemetry, or, for ``reward_fn=None``,
        the same default the single env pays (minus the net power in kW).
        One reward contract, one health contract.

        With ``auto_reset`` set, an env whose episode ended (terminated or
        truncated) resets alone before the step returns: its observation
        is the new episode's first one, the ended episode's last
        observation rides ``info["final_observation"]``, and its
        ``info["seed"]`` is the new episode's applied seed (drawn from the
        env's own stream of the constructor's ``seed_sequence``, OS
        entropy when none was given). The other envs' dwellings are not
        touched by the masked reset: their next steps are bitwise the
        un-reset run's.
        """
        arr = np.asarray(actions, dtype=np.float64)
        arr = np.ascontiguousarray(arr)
        expected = (self.num_envs, self._action_dim)
        if arr.shape != expected:
            raise ValueError(f"expected actions shape {expected}, got {arr.shape}")

        rewards: list[float] = []
        dones: list[bool] = []
        truncs: list[bool] = []
        infos: list[dict[str, Any]] = []
        plans = self._env_plans()
        if rust_batch_step is not None:
            if self._fast_path_ready():
                # The precompiled plan: no per-step compile. Same rows,
                # observations and info as the legacy call.
                raw = _extension_batch_step_with_plan(
                    self._dwellings,
                    arr,
                    plans,
                    self._action_plan,
                    self._obs_buffer,
                    True,
                )
            else:
                # include_step_dict=True: the reward reads each environment's
                # step dict, so this caller asks for it; the default spares
                # consumers that read the buffer alone.
                raw = rust_batch_step(
                    self._dwellings,
                    arr,
                    plans,
                    self._action_layout,
                    self._signal_type_by_equipment,
                    self._action_bounds,
                    self._obs_buffer,
                    True,
                )
            for dwelling, row in zip(self._dwellings, raw, strict=True):
                step_data = row["step"]
                if step_data is None:
                    # A failed step terminates the episode and carries no
                    # step dict to build a context from; its reward stays
                    # the 0.0 a failed step has always reported.
                    rewards.append(0.0)
                else:
                    rewards.append(self._reward_for(step_data, dwelling))
                dones.append(bool(row["terminated"]))
                truncs.append(bool(row["truncated"]))
                info = dict(row.get("info", {}))
                info["step"] = step_data
                infos.append(info)
        else:
            # Every row is validated, then every row's clamp count and control
            # signals are applied, both before any dwelling steps: a refused
            # action or clamp-limit violation in one environment leaves every
            # dwelling unstepped, matching native legacy batch_step ordering.
            rows = list(zip(self._dwellings, arr, strict=True))
            prepared = [
                self._prepare_actions(dwelling, action_row)
                for dwelling, action_row in rows
            ]
            for (dwelling, action_row), signals in zip(rows, prepared, strict=True):
                self._apply_actions(dwelling, action_row, signals)
            for idx, dwelling in enumerate(self._dwellings):
                step_data, terminated, info = _python_step_row(
                    dwelling, plans[idx], self._obs_buffer[idx]
                )
                if step_data is None:
                    rewards.append(0.0)
                else:
                    rewards.append(self._reward_for(step_data, dwelling))
                dones.append(terminated)
                truncs.append(False)
                infos.append(info)

        # Every step row reports the env's current episode seed, the same
        # field (and the same omission before the env's first reset) the
        # single-dwelling environment carries. The seed the row's step ran
        # under is the one this env's state is seeded with.
        for idx, info in enumerate(infos):
            if self._applied_seeds[idx] is not None:
                info["seed"] = self._applied_seeds[idx]

        # One contiguous n_envs x n_fields allocation per step by default:
        # an observation a caller keeps across steps is never overwritten.
        # copy=False returns the buffer itself, overwritten by the next
        # step() or reset().
        obs = self._obs_buffer.copy() if self._copy else self._obs_buffer
        reward_arr = np.asarray(rewards, dtype=np.float64)
        done_arr = np.asarray(dones, dtype=np.bool_)
        trunc_arr = np.asarray(truncs, dtype=np.bool_)

        for info in infos:
            info.update(self._obs_bound_info)

        self._steps_elapsed += 1
        auto_trunc = self._steps_elapsed >= self._max_steps
        trunc_arr = np.logical_or(trunc_arr, auto_trunc)
        for idx, trunc in enumerate(auto_trunc.tolist()):
            if trunc:
                infos[idx]["truncated"] = True
                # The episode's end finalises the dwelling's run: the
                # finished RunResult is the episode's report surface.
                self._run_results[idx] = self._dwellings[idx].finish()

        if self._auto_reset:
            self._auto_reset_ended(obs, done_arr, trunc_arr, infos)

        return obs, reward_arr, done_arr, trunc_arr, infos

    def _auto_reset_ended(
        self,
        obs: np.ndarray,
        done_arr: np.ndarray,
        trunc_arr: np.ndarray,
        infos: list[dict[str, Any]],
    ) -> None:
        """The masked auto-reset: every env whose episode ended
        (terminated or truncated) resets alone, from the per-env seed its
        stream spawns next; the other envs' dwellings are not touched, so
        their next steps are bitwise the un-reset run's. The ended env's
        returned observation is the new episode's first one, with the
        ended episode's last observation under
        ``info["final_observation"]``; its ``info["seed"]`` is the new
        episode's applied seed, and the finished episode's ``RunResult``
        stays on ``run_results`` until the next truncation replaces it."""
        plans = self._env_plans()
        for idx in range(self.num_envs):
            if not (done_arr[idx] or trunc_arr[idx]):
                continue
            infos[idx]["final_observation"] = obs[idx].copy()
            applied_seed = self._next_episode_seed(idx)
            self._dwellings[idx].restore_state(
                self._initial_snapshots[idx], applied_seed
            )
            self._applied_seeds[idx] = applied_seed
            infos[idx]["seed"] = applied_seed
            self._steps_elapsed[idx] = 0
            self._dwellings[idx].observe_into(plans[idx], self._obs_buffer[idx])
            obs[idx] = self._obs_buffer[idx].copy()

    @property
    def unwrapped(self) -> VecDwellingGymEnv:
        return self

    @property
    def run_results(self) -> list[Any]:
        """Each dwelling's finished run ``RunResult``, once its episode has
        run to truncation (``None`` before that, cleared on ``reset()``)."""
        return self._run_results

    @property
    def envs(self) -> list[Any]:
        """The underlying dwellings, one per environment: their live
        ``health()`` reads at any step."""
        return self._dwellings

    def close(self, **kwargs: Any) -> None:
        """The base `VectorEnv.close`'s bookkeeping when Gymnasium is
        installed (`closed` set once, `close_extras` called); the
        dwellings hold no resources of their own to release."""
        del kwargs
        # The runtime base is the real VectorEnv whenever Gymnasium is
        # installed; the fallback's close is this branch's own.
        if _HAS_VECTOR_BASE:
            _VectorEnvBaseRuntime.close(self)  # pyright: ignore[reportUnknownMemberType, reportAttributeAccessIssue]
        else:
            self.closed = True

    def close_extras(self, **kwargs: Any) -> None:
        """The fleet's dwellings need no external resource release."""
        del kwargs

    def env_method(
        self,
        method_name: str,
        *args: Any,
        indices: Sequence[int] | None = None,
        **kwargs: Any,
    ) -> list[Any]:
        if indices is None:
            indices = range(self.num_envs)
        out: list[Any] = []
        for idx in indices:
            out.append(getattr(self._dwellings[idx], method_name)(*args, **kwargs))
        return out
