"""Gymnasium environment for single-dwelling RL control."""

from __future__ import annotations

import math
import numbers
import secrets
import warnings
from collections.abc import Callable, Collection, Mapping, Sequence
from dataclasses import dataclass
from datetime import timedelta
from typing import TYPE_CHECKING, Any, TypedDict, cast

import numpy as np

from hares._hares import (
    ActionPlan,
    DRLevel,
    Mode,
    SimulationConfig,
    clip_action,
)
from hares._hares import (
    Actor as PyActor,
)
from hares._hares import (
    ControlSignal as PyControlSignal,
)
from hares._hares import (
    Dwelling as PyDwelling,
)

if TYPE_CHECKING:
    import gymnasium as gym
    from gymnasium import spaces

    # The extension's step() returns a plain dict at runtime; its declared
    # shape lives in hares._hares_types.
    from hares._hares_types import StepResult, TelemetryZoneDict

    # The env's observations and actions are float64 ndarrays.
    _GYM_BASE = gym.Env[np.ndarray, np.ndarray]
else:
    try:
        import gymnasium as gym
        from gymnasium import spaces

        _GYM_BASE = gym.Env
    except ImportError:  # pragma: no cover - optional dependency
        gym = None
        spaces = None
        _GYM_BASE = object

_BROAD_LOW = -1.0e6
_BROAD_HIGH = 1.0e6

_warned_initial_nan: bool = False


# ---------------------------------------------------------------------------
# Typed config
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class GymDwellingConfig:
    """Configuration for a single dwelling used by the gym environment.

    Use ``sim_config`` to pass simulation-level settings (time resolution,
    output verbosity, etc.) instead of the old untyped ``kwargs`` dict.

    ``actors`` registers actors on the dwelling before the construction
    snapshot, so the episode lifecycle (every ``reset()``'s restore) carries
    them: each entry is an ``hares.Actor`` instance or a mapping of the
    registry form ``{"actor_type": ..., "name": ..., "parameters": {...}}``.
    An actor added to ``env.dwelling`` after construction is outside the
    snapshot and makes every ``reset()`` fail the actor-count check.
    """

    hpxml: str
    schedule: str
    weather: str
    defaults: str | None = None
    sim_config: SimulationConfig | None = None
    actors: Sequence[Any] | None = None


# ---------------------------------------------------------------------------
# Typed return contracts
# ---------------------------------------------------------------------------


class RewardContext(TypedDict):
    step: StepResult
    telemetry_zone: TelemetryZoneDict
    telemetry_equipment: dict[str, Any]
    total_power_w: float


# ---------------------------------------------------------------------------
# Internal helpers
# ---------------------------------------------------------------------------


def validated_config_actors(actors: object) -> list[Any]:
    """The env config's actor surface: each entry is an ``hares.Actor``
    instance or a mapping of the registry form ``{"actor_type", "name",
    "parameters"}``. Anything else is the caller's error, named by entry
    and type, refused at construction instead of the first reset."""
    if actors is None:
        return []
    if not isinstance(actors, (list, tuple)):
        raise TypeError(
            "actors must be a list or tuple of Actor instances or mappings, "
            f"got {type(actors).__name__}"
        )
    entries: Sequence[Any] = cast("Sequence[Any]", actors)
    out: list[Any] = []
    for entry in entries:
        if isinstance(entry, Mapping):
            mapping = cast("Mapping[str, Any]", entry)
            required = {"actor_type", "name"}
            missing = required - set(mapping)
            if missing:
                raise ValueError(
                    f"an actors mapping entry requires actor_type and name keys "
                    f"(parameters is optional); missing {sorted(missing)} in {sorted(mapping)}"
                )
            unknown = set(mapping) - required - {"parameters"}
            if unknown:
                raise ValueError(
                    f"an actors mapping entry accepts only actor_type, name and "
                    f"parameters keys; unknown {sorted(unknown)}"
                )
            actor_type = mapping["actor_type"]
            name = mapping["name"]
            parameters: Any = mapping.get("parameters")
            if not isinstance(actor_type, str):
                raise TypeError(
                    f"actors entry's actor_type must be a string, got {type(actor_type).__name__}"
                )
            if not isinstance(name, str):
                raise TypeError(
                    f"actors entry's name must be a string, got {type(name).__name__}"
                )
            if parameters is not None and not isinstance(parameters, Mapping):
                raise TypeError(
                    f"actors entry's parameters must be a mapping or None, "
                    f"got {type(parameters).__name__}"
                )
            out.append(("registry", actor_type, name, parameters))
        elif isinstance(entry, PyActor):
            out.append(("instance", entry))
        else:
            raise TypeError(
                "each actors entry must be an Actor instance or a mapping of "
                f"{{actor_type, name, parameters}}, got {type(entry).__name__}: {entry!r}"
            )
    return out


def _normalize_config(config: object) -> GymDwellingConfig:
    """The gym accepts only its typed config: any other value, a mapping
    among them, is the caller's error, named by type."""
    if not isinstance(config, GymDwellingConfig):
        raise TypeError(
            f"config must be a GymDwellingConfig, got {type(config).__name__}"
        )
    return config


def validate_reward_fn(reward_fn: object) -> None:
    """The reward is the callable's own or, for None, the batch path's
    default; any other value is the caller's error, named by field and
    type, refused at construction instead of the first step."""
    if reward_fn is not None and not callable(reward_fn):
        raise TypeError(
            f"reward_fn must be callable or None, got {type(reward_fn).__name__}"
        )


def validated_observation_fields(observation_fields: object) -> list[str]:
    """Only a list or tuple of strings is accepted: a bare string would
    iterate per character, and a non-string element would fail later and
    far from the cause. The error names the field, the type and the
    value."""
    if not isinstance(observation_fields, (list, tuple)):
        raise TypeError(
            "observation_fields must be a list or tuple of strings, "
            f"got {type(observation_fields).__name__}: {observation_fields!r}"
        )
    fields = cast("list[object] | tuple[object, ...]", observation_fields)
    out: list[str] = []
    for field in fields:
        if not isinstance(field, str):
            raise TypeError(
                "observation_fields must be a list or tuple of strings, "
                f"got element {field!r} of type {type(field).__name__}"
            )
        out.append(field)
    return out


def validate_episode_length(episode_length: object) -> None:
    """An episode must be a positive timedelta: a non-positive one would
    otherwise coerce to a silent one-step episode, and any other type
    would fail on its first attribute access. The error names the field
    and the value."""
    if not isinstance(episode_length, timedelta):
        raise TypeError(
            f"episode_length must be a timedelta, got {type(episode_length).__name__}"
        )
    if episode_length.total_seconds() <= 0:
        raise ValueError(
            f"episode_length must be at least one step, got {episode_length}"
        )


def validated_auto_reset(auto_reset: object) -> bool:
    """The auto-reset flag is a bool: any other value (a numpy bool among
    them) is the caller's error, named by type, refused at construction
    instead of read as a truthiness."""
    if not isinstance(auto_reset, bool):
        raise TypeError(f"auto_reset must be a bool, got {type(auto_reset).__name__}")
    return auto_reset


def validated_seed_sequence(seed_sequence: object) -> np.random.SeedSequence | None:
    """The episode-seed source is a SeedSequence or None: any other value
    is the caller's error, named by type, refused at construction instead
    of failing at the first spawn."""
    if seed_sequence is None:
        return None
    if not isinstance(seed_sequence, np.random.SeedSequence):
        raise TypeError(
            "seed_sequence must be a numpy.random.SeedSequence or None, got "
            f"{type(seed_sequence).__name__}"
        )
    return seed_sequence


def validated_reset_seed(
    seed: object,
) -> int | np.random.SeedSequence | None:
    """The reset seed is an integer in the u64 range, a SeedSequence or
    None: any other value is the caller's error, named by type, and an
    integer outside the u64 range (negative or over 2**64-1) is named by
    value, both refused before the reset touches a dwelling, so a
    refused seed leaves the env's state exactly as it was. An
    integer-like value (a numpy integer among them) is converted once to
    the Python integer the ``seed + env index`` form reads, so a caller's
    seed is never silently dropped."""
    if seed is None or isinstance(seed, np.random.SeedSequence):
        return seed
    if isinstance(seed, numbers.Integral):
        value = int(seed)
        if value < 0 or value > 2**64 - 1:
            raise ValueError(
                f"seed must be in the u64 range [0, {2**64 - 1}], got {value}"
            )
        return value
    raise TypeError(
        "seed must be an int, a numpy.random.SeedSequence or None, got "
        f"{type(seed).__name__}"
    )


def validated_bounds_overrides(
    overrides: Mapping[str, tuple[float, float]] | None,
    declared_fields: Sequence[str],
) -> None:
    """The bounds overrides are keyed by the declared observation fields:
    an unknown key would leave the default bound in place with no error
    (the caller's intended correction never lands), so it is refused
    naming the key and the declared fields; each pair must be finite with
    ``low < high`` (an inverted or non-finite pair is the caller's error),
    both refused at construction instead of the first step."""
    if not overrides:
        return
    declared = sorted(declared_fields)
    for key, pair in overrides.items():
        if key not in declared_fields:
            raise ValueError(
                f"field_bounds_overrides key `{key}` is not in the declared "
                f"observation fields {declared}"
            )
        low, high = float(pair[0]), float(pair[1])
        if not (math.isfinite(low) and math.isfinite(high)):
            raise ValueError(
                f"field_bounds_overrides[{key!r}] must be finite, got ({low}, {high})"
            )
        if low >= high:
            raise ValueError(
                f"field_bounds_overrides[{key!r}] must satisfy low < high, "
                f"got ({low}, {high})"
            )


# The reserved action-target vocabulary and the fields each accepts, the
# canonical peer of the engine's ActionPlan target/signal-kind pairing.
_RESERVED_TARGET_FIELDS: dict[str, tuple[str, ...]] = {
    "@plug_loads": ("multiplier", "usage_multiplier"),
    "@appliances": ("multiplier", "usage_multiplier"),
    "@water_heaters": ("multiplier", "usage_multiplier"),
    "@occupancy": ("occupancy_multiplier", "multiplier"),
    "@natural_ventilation": ("open_fraction", "natural_ventilation_open_fraction"),
}
_RESERVED_TARGET_SIGNAL_TYPES: dict[str, str] = {
    "@plug_loads": "UsageMultiplier",
    "@appliances": "UsageMultiplier",
    "@water_heaters": "UsageMultiplier",
    "@occupancy": "OccupancyMultiplier",
    "@natural_ventilation": "NaturalVentilationOpenFraction",
}
_USAGE_GROUP_TARGETS: frozenset[str] = frozenset(
    {"@plug_loads", "@appliances", "@water_heaters"}
)
_OCCUPANCY_TARGET = "@occupancy"
_NAT_VENT_TARGET = "@natural_ventilation"
_NAT_VENT_FIELDS: frozenset[str] = frozenset(
    {"open_fraction", "natural_ventilation_open_fraction"}
)


def _reserved_target_signal_type(equipment: str, fields: Sequence[str]) -> str:
    """The signal type a reserved target compiles to, refusing an unknown
    ``@`` target or a field outside its canonical vocabulary."""
    expected = _RESERVED_TARGET_SIGNAL_TYPES.get(equipment)
    if expected is None:
        supported = ", ".join(sorted(_RESERVED_TARGET_SIGNAL_TYPES))
        raise ValueError(
            f"unknown reserved action target {equipment!r}; supported targets are {supported}"
        )
    allowed = _RESERVED_TARGET_FIELDS[equipment]
    for field in fields:
        if field.lower() not in allowed:
            raise ValueError(
                f"unsupported {expected} field {field!r} on reserved target {equipment!r}"
            )
    return expected


def sorted_action_layout(
    action_space_config: Mapping[str, Sequence[str]],
) -> tuple[list[tuple[str, str]], dict[str, str]]:
    layout: list[tuple[str, str]] = []
    type_by_equipment: dict[str, str] = {}
    for equipment in sorted(action_space_config):
        fields = sorted(str(field) for field in action_space_config[equipment])
        if not fields:
            raise ValueError(f"action_space_config[{equipment!r}] must not be empty")
        seen_fields: set[str] = set()
        for field in fields:
            normalized = field.lower()
            if normalized in seen_fields:
                raise ValueError(
                    f"duplicate action field {field!r} on target {equipment!r}; "
                    "field names are case-insensitive"
                )
            seen_fields.add(normalized)
        if equipment.startswith("@"):
            sig_type = _reserved_target_signal_type(equipment, fields)
        else:
            sig_type = _infer_signal_type(fields)
            if sig_type in {
                "OccupancyMultiplier",
                "NaturalVentilationOpenFraction",
            }:
                raise ValueError(
                    f"action_space_config[{equipment!r}] infers {sig_type}, which "
                    "applies only to its reserved @-target"
                )
        if (
            sig_type == "ThermalSetpoint"
            and not {field.lower() for field in fields} & _SETPOINT_FIELDS
        ):
            raise ValueError(
                f"action_space_config[{equipment!r}] has deadband_c but no setpoint field: "
                "a ThermalSetpoint deadband applies only with a named setpoint"
            )
        type_by_equipment[equipment] = sig_type
        for field in fields:
            layout.append((equipment, field))
    return layout, type_by_equipment


_SETPOINT_FIELDS = {"heating_setpoint_c", "cooling_setpoint_c", "heat_c", "cool_c", "setpoint_c"}


def _validate_reactive_setpoint_fields(fields: Collection[str]) -> None:
    for field in sorted(fields):
        if field not in {"var", "reactive_power_var", "release"}:
            raise ValueError(f"unsupported ReactiveSetpoint field {field!r}")
    if "var" not in fields and "reactive_power_var" not in fields:
        raise ValueError('ReactiveSetpoint requires a "var" field')


def _validate_demand_response_fields(fields: Collection[str]) -> None:
    if "level" not in fields:
        raise ValueError('DemandResponse requires a "level" field')
    if "duration_s_present" in fields and "duration_s" not in fields:
        raise ValueError(
            "DemandResponse carries duration_s_present without a duration_s field"
        )


def _infer_signal_type(fields: Sequence[str]) -> str:
    normalized = {field.lower() for field in fields}
    # Only ReactiveSetpoint accepts release. Check it before the legacy
    # reactive_power_var -> PowerSetpoint inference so the alias cannot
    # turn a release layout into a power layout that ignores the flag.
    if "release" in normalized:
        _validate_reactive_setpoint_fields(normalized)
        return "ReactiveSetpoint"
    if normalized & (_SETPOINT_FIELDS | {"deadband_c"}):
        return "ThermalSetpoint"
    if normalized & {"active_power_w", "reactive_power_var"}:
        return "PowerSetpoint"
    if normalized & {"max_power_w", "ramp_rate_w_per_s"}:
        return "PowerLimit"
    if normalized & {"target_soc", "soc", "min_soc", "max_soc"}:
        return "SOCTarget"
    if "occupancy_multiplier" in normalized:
        return "OccupancyMultiplier"
    if normalized & {"multiplier", "usage_multiplier"}:
        for field in sorted(normalized - {"multiplier", "usage_multiplier"}):
            raise ValueError(f"unsupported UsageMultiplier field {field!r}")
        return "UsageMultiplier"
    if normalized & _NAT_VENT_FIELDS:
        return "NaturalVentilationOpenFraction"
    if normalized & {"fraction", "load_fraction"}:
        return "LoadFraction"
    if normalized & {"on_fraction", "duty_cycle", "period_s"}:
        return "DutyCycle"
    if normalized & {"target_rh", "min_rh", "max_rh"}:
        return "HumiditySetpoint"
    if normalized & {"connected"}:
        return "GridConnect"
    if normalized & {"enabled", "solar_only_charging"}:
        return "SelfConsumption"
    if "var" in normalized:
        _validate_reactive_setpoint_fields(normalized)
        return "ReactiveSetpoint"
    if "mode" in normalized:
        return "ModeOverride"
    if normalized & {"level", "duration_s", "duration_s_present"}:
        _validate_demand_response_fields(normalized)
        return "DemandResponse"
    raise ValueError(f"unsupported action field set: {sorted(fields)}")


# The Python-side action-field bounds table: the same fields with the same
# bounds as the engine's exposed table, pinned in both directions by
# test_python_action_bounds_match_the_engine.
_ACTION_FIELD_BOUNDS: dict[str, tuple[float, float]] = {
    "connected": (0.0, 1.0),
    "cool_c": (-50.0, 80.0),
    "cooling_setpoint_c": (-50.0, 80.0),
    "duration_s": (0.0, 1.0e6),
    "duration_s_present": (0.0, 1.0),
    "duty_cycle": (0.0, 1.0),
    "enabled": (0.0, 1.0),
    "fraction": (0.0, 1.0),
    "heat_c": (-50.0, 80.0),
    "heating_setpoint_c": (-50.0, 80.0),
    "level": (0.0, 4.0),
    "load_fraction": (0.0, 1.0),
    "max_rh": (0.0, 1.0),
    "max_soc": (0.0, 1.0),
    "min_rh": (0.0, 1.0),
    "min_soc": (0.0, 1.0),
    "mode": (-1.0, 12.0),
    "multiplier": (0.0, 1.0e6),
    "natural_ventilation_open_fraction": (0.0, 1.0),
    "occupancy_multiplier": (0.0, 1.0e6),
    "on_fraction": (0.0, 1.0),
    "open_fraction": (0.0, 1.0),
    "release": (0.0, 1.0),
    "setpoint_c": (-50.0, 80.0),
    "soc": (0.0, 1.0),
    "solar_only_charging": (0.0, 1.0),
    "target_rh": (0.0, 1.0),
    "target_soc": (0.0, 1.0),
    "usage_multiplier": (0.0, 1.0e6),
    "var": (-1.0e6, 1.0e6),
}


def field_bounds(field: str) -> tuple[float, float]:
    name = field.lower()
    if name in _ACTION_FIELD_BOUNDS:
        return _ACTION_FIELD_BOUNDS[name]
    return (_BROAD_LOW, _BROAD_HIGH)


def action_bounds(dwelling: PyDwelling, equipment: str, field: str) -> tuple[float, float]:
    """A deadband is held to the range of the target's thermostat class; the
    operable-window target carries the release-enabled ``[-1, 1]`` interval so
    ``ActionPlan.NAT_VENT_RELEASE`` is an accepted action value."""
    if field.lower() == "deadband_c":
        band = dwelling.thermostat_band_range(equipment)
        if band is None:
            raise ValueError(
                f"equipment {equipment!r} has no thermostat band for a deadband_c action"
            )
        return band
    if equipment == _NAT_VENT_TARGET and field.lower() in _NAT_VENT_FIELDS:
        return (float(ActionPlan.NAT_VENT_RELEASE), 1.0)
    return field_bounds(field)


def observation_field_bounds(field: str) -> tuple[float, float]:
    """The observation vocabulary's bounds table, one entry per key the
    frozen plan resolves (the plan is the one vocabulary; a key this
    table recognizes but the plan refuses fails the plan's build at
    reset, naming it). `equipment_power` is the signed watts the
    equipment report (generation is negative by contract, so a PV
    home's producing step is inside the Box); `zone_temp`'s floor is the
    free-float range a vacant zone in design weather reaches, below the
    outdoor design floor of -50 C."""
    key = field.strip().lower()
    if key in {"outdoor_temp", "outdoor_temp_c"}:
        return (-50.0, 55.0)
    if key == "outdoor_humidity_ratio":
        return (0.0, 0.1)
    if key == "total_power_w":
        return (-100_000.0, 100_000.0)
    if key == "gas_power_w":
        return (0.0, _BROAD_HIGH)
    if key == "conditioned_living_air_temp_c":
        return (-80.0, 50.0)
    if key == "aux_strip_frac":
        return (0.0, 1.0)
    if key == "ev_connected":
        return (0.0, 1.0)
    if key == "ev_connected_soc":
        return (0.0, 1.0)
    if key == "reactive_power_var":
        return (-100_000.0, 100_000.0)
    if key == "grid_frequency_hz":
        return (40.0, 80.0)
    if key == "nominal_frequency_hz":
        return (50.0, 60.0)
    if _bracket_name(key, "zone_temp") is not None:
        return (-80.0, 50.0)
    if _bracket_name(key, "setpoint_heat") is not None:
        return (0.0, 50.0)
    if _bracket_name(key, "setpoint_cool") is not None:
        return (0.0, 50.0)
    if _bracket_name(key, "zone_energy_balance") is not None:
        return (_BROAD_LOW, _BROAD_HIGH)
    if _bracket_name(key, "equipment_soc") is not None:
        return (0.0, 1.0)
    if _bracket_name(key, "equipment_power") is not None:
        return (-100_000.0, 100_000.0)
    if _bracket_name(key, "mass_node_temp") is not None:
        return (-80.0, 50.0)
    if _bracket_name(key, "ev_connected") is not None:
        return (0.0, 1.0)
    if _bracket_name(key, "ev_connected_soc") is not None:
        return (0.0, 1.0)
    if _bracket_name(key, "end_use_electric_w") is not None:
        return (-100_000.0, 100_000.0)
    if _bracket_name(key, "end_use_fuel_w") is not None:
        return (0.0, _BROAD_HIGH)
    if _bracket_name(key, "heat_flow") is not None:
        return (_BROAD_LOW, _BROAD_HIGH)
    if key in {"battery_soc", "ev_soc"}:
        return (0.0, 1.0)
    if key in {"time_sin", "time_cos"}:
        return (-1.0, 1.0)
    if key == "schedule_row":
        return (0.0, _BROAD_HIGH)
    if key == "occupants_present":
        return (0.0, _BROAD_HIGH)
    if key == "clock_hour":
        return (0.0, 24.0)
    if key == "clock_day":
        return (1.0, 366.0)
    if key == "clock_step":
        return (0.0, _BROAD_HIGH)
    return (_BROAD_LOW, _BROAD_HIGH)


def _bracket_name(field: str, prefix: str) -> str | None:
    head = f"{prefix}["
    if not field.startswith(head) or not field.endswith("]"):
        return None
    return field[len(head) : -1]


# ---------------------------------------------------------------------------
# Public helpers
# ---------------------------------------------------------------------------


def _integer_action_code(value: float, field: str, low: int, high: int) -> int:
    """A discrete action's exact integer code, never clipped or truncated."""
    if not math.isfinite(value) or not value.is_integer():
        raise ValueError(f"{field} action must be an exact integer, got {value}")
    code = int(value)
    if not low <= code <= high:
        raise ValueError(f"{field} action {value} is outside [{low}, {high}]")
    return code


def validate_discrete_action(signal_type: str, field: str, value: float) -> None:
    """Validate a raw discrete column before the continuous clip path runs."""
    field = field.lower()
    if signal_type == "ModeOverride" and field == "mode":
        _integer_action_code(value, field, -1, 12)
    elif signal_type == "DemandResponse":
        if field == "level":
            _integer_action_code(value, field, 0, 4)
        elif field == "duration_s_present":
            _integer_action_code(value, field, 0, 1)
    elif signal_type == "ReactiveSetpoint" and field == "release":
        _integer_action_code(value, field, 0, 1)


def build_control_signal(signal_type: str, values: Mapping[str, float]) -> Any:
    """Build a typed ``PyControlSignal`` from a signal type name and field values.

    All branches call the typed static constructors on ``PyControlSignal``
    rather than building untyped dicts.
    """
    lower = {k.lower(): float(v) for k, v in values.items()}
    if "release" in lower and signal_type != "ReactiveSetpoint":
        raise ValueError(
            f'reserved field "release" is only supported for ReactiveSetpoint, not {signal_type!r}'
        )
    if signal_type == "ThermalSetpoint":
        return PyControlSignal.thermal_setpoint(
            heat_c=lower.get("heating_setpoint_c", lower.get("heat_c", lower.get("setpoint_c"))),
            cool_c=lower.get("cooling_setpoint_c", lower.get("cool_c")),
            deadband_c=lower.get("deadband_c"),
        )
    if signal_type == "PowerSetpoint":
        return PyControlSignal.power_setpoint(
            active_power_w=lower.get("active_power_w", 0.0),
            reactive_power_var=lower.get("reactive_power_var"),
            min_soc=lower.get("min_soc"),
            max_soc=lower.get("max_soc"),
        )
    if signal_type == "ReactiveSetpoint":
        _validate_reactive_setpoint_fields(lower.keys())
        release = _integer_action_code(lower.get("release", 0.0), "release", 0, 1)
        setpoint = PyControlSignal.reactive_setpoint(
            var=lower["var"] if "var" in lower else lower["reactive_power_var"],
        )
        if release == 1:
            return PyControlSignal.reactive_mode_release()
        return setpoint
    if signal_type == "ModeOverride":
        if "mode" not in lower:
            raise ValueError('ModeOverride requires a "mode" field')
        mode = _integer_action_code(lower["mode"], "mode", -1, 12)
        if mode == int(ActionPlan.MODE_RELEASE):
            return PyControlSignal.mode_override_release()
        return PyControlSignal.mode_override(Mode.from_code(mode))
    if signal_type == "DemandResponse":
        _validate_demand_response_fields(lower.keys())
        level = _integer_action_code(lower["level"], "level", 0, 4)
        duration_s = lower.get("duration_s")
        duration_present = _integer_action_code(
            lower.get("duration_s_present", 1.0), "duration_s_present", 0, 1
        )
        if duration_present == 0:
            duration_s = None
        return PyControlSignal.demand_response(
            DRLevel.from_code(level), duration_s=duration_s
        )
    if signal_type == "PowerLimit":
        return PyControlSignal.power_limit(
            max_power_w=lower.get("max_power_w", 0.0),
            ramp_rate_w_per_s=lower.get("ramp_rate_w_per_s"),
        )
    if signal_type == "SOCTarget":
        return PyControlSignal.soc_target(
            target=lower.get("target_soc", lower.get("soc", 0.0)),
            min=lower.get("min_soc"),
            max=lower.get("max_soc"),
        )
    if signal_type == "LoadFraction":
        return PyControlSignal.load_fraction(
            fraction=lower.get("fraction", lower.get("load_fraction", 0.0)),
        )
    if signal_type == "DutyCycle":
        return PyControlSignal.duty_cycle(
            on_fraction=lower.get("on_fraction", lower.get("duty_cycle", 0.0)),
            period_s=lower.get("period_s"),
        )
    if signal_type == "HumiditySetpoint":
        return PyControlSignal.humidity_setpoint(
            target_rh=lower.get("target_rh", 0.0),
            min_rh=lower.get("min_rh"),
            max_rh=lower.get("max_rh"),
        )
    if signal_type == "GridConnect":
        return PyControlSignal.grid_connect(
            connected=lower.get("connected", 0.0) >= 0.5,
        )
    if signal_type == "SelfConsumption":
        return PyControlSignal.self_consumption(
            enabled=lower.get("enabled", 0.0) >= 0.5,
            solar_only_charging=lower.get("solar_only_charging", 0.0) >= 0.5,
        )
    if signal_type == "UsageMultiplier":
        if "multiplier" in lower:
            multiplier = lower["multiplier"]
        elif "usage_multiplier" in lower:
            multiplier = lower["usage_multiplier"]
        else:
            raise ValueError('UsageMultiplier requires a "multiplier" field')
        return PyControlSignal.usage_multiplier(multiplier)
    raise ValueError(f"unsupported signal type: {signal_type!r}")


def _alias_action_value(
    values: Mapping[str, float], names: Sequence[str]
) -> float:
    lower = {key.lower(): value for key, value in values.items()}
    for name in names:
        if name in lower:
            return lower[name]
    raise ValueError(f"missing required field: one of {list(names)}")


def _check_control(dwelling: PyDwelling, equipment: str, signal: Any) -> None:
    """Refuse a signal the named equipment would refuse at queue time,
    preserving a ``ValueError`` and mapping any other exception to one."""
    try:
        dwelling.check_control(equipment, signal)
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError(str(exc)) from exc


def prepare_action_dispatch(
    dwelling: PyDwelling,
    action_layout: Sequence[tuple[str, str]],
    signal_type_by_equipment: Mapping[str, str],
    action_low: np.ndarray,
    action_high: np.ndarray,
    action: Sequence[float],
) -> list[tuple[str, Any]]:
    """Validate and prepare one dwelling's action row without changing the
    dwelling, returning the ordered dispatch list the apply step consumes.

    The screen is the compiled plan's own: finite values, exact integer
    discrete codes, fail-closed rejection of a negative operable-window value
    other than the exact release sentinel, then the per-column clip. Reserved
    equipment groups expand against the live roster through the engine's typed
    usage-group classification and every matched unit is capability-checked
    before any mutation; ``@occupancy`` and ``@natural_ventilation`` produce
    their dwelling setter payloads. A refused row leaves the dwelling
    untouched.
    """
    raw = [float(value) for value in action]
    release = float(ActionPlan.NAT_VENT_RELEASE)
    for index, (equipment, field) in enumerate(action_layout):
        value = raw[index]
        if not math.isfinite(value):
            raise ValueError(
                f"action value at index {index} for {equipment}.{field} "
                f"is not finite: {value}"
            )
        validate_discrete_action(
            signal_type_by_equipment[equipment], field, value
        )
        if (
            equipment == _NAT_VENT_TARGET
            and field.lower() in _NAT_VENT_FIELDS
            and value < 0.0
            and value != release
        ):
            raise ValueError(
                f"natural ventilation value at index {index} for {equipment}.{field} "
                f"is negative ({value}): the only accepted negative value is "
                f"{release} (release)"
            )

    clipped = np.clip(
        np.asarray(raw, dtype=np.float64), action_low, action_high
    )
    action_values: dict[str, dict[str, float]] = {}
    for (equipment, field), value in zip(
        action_layout, clipped, strict=True
    ):
        action_values.setdefault(equipment, {})[field] = float(value)

    dispatch: list[tuple[str, Any]] = []
    for equipment in sorted(action_values):
        values = action_values[equipment]
        if equipment in _USAGE_GROUP_TARGETS:
            signal = build_control_signal(
                signal_type_by_equipment[equipment], values
            )
            for member in dwelling.usage_group_targets(equipment):
                _check_control(dwelling, member, signal)
                dispatch.append((member, signal))
        elif equipment == _OCCUPANCY_TARGET:
            multiplier = _alias_action_value(
                values, ("occupancy_multiplier", "multiplier")
            )
            if not math.isfinite(multiplier) or multiplier < 0.0:
                raise ValueError(
                    f"occupancy_multiplier must be finite and >= 0, got {multiplier}"
                )
            dispatch.append((equipment, multiplier))
        elif equipment == _NAT_VENT_TARGET:
            value = _alias_action_value(
                values, ("open_fraction", "natural_ventilation_open_fraction")
            )
            if value == release:
                override: float | None = None
            elif not math.isfinite(value) or not 0.0 <= value <= 1.0:
                raise ValueError(
                    "natural_ventilation_open_fraction_override must be finite "
                    f"and in [0, 1], got {value}"
                )
            else:
                override = value
            dispatch.append((equipment, override))
        else:
            signal = build_control_signal(
                signal_type_by_equipment[equipment], values
            )
            _check_control(dwelling, equipment, signal)
            dispatch.append((equipment, signal))
    return dispatch


def apply_action_dispatch(
    dwelling: PyDwelling,
    action_layout: Sequence[tuple[str, str]],
    action: Sequence[float],
    dispatch: Sequence[tuple[str, Any]],
) -> None:
    """Record the row's clamp count through the extension's counted clip,
    then dispatch every prepared equipment signal and dwelling setter."""
    clip_action(dwelling, [float(value) for value in action], list(action_layout))
    for target, payload in dispatch:
        if target == _OCCUPANCY_TARGET:
            dwelling.set_occupancy_multiplier(payload)
        elif target == _NAT_VENT_TARGET:
            dwelling.set_natural_ventilation_open_fraction_override(payload)
        else:
            dwelling.apply_control(target, payload)


def drain_step_warnings(dwelling: Any) -> tuple[int, list[str]]:
    """Drain warnings accumulated on ``dwelling`` during the step just taken.

    Returns ``(warning_count, messages)`` matching the Rust ``batch_step``
    info contract: the count is an int published under
    ``info["warning_count"]`` on every step, while the messages go under
    ``info["warnings"]`` only when the count is non-zero.
    ``Dwelling.take_warnings()`` drains, so each warning is surfaced exactly
    once.
    """
    messages = [str(message) for message in dwelling.take_warnings()]
    return len(messages), messages


# ---------------------------------------------------------------------------
# Gymnasium environment
# ---------------------------------------------------------------------------


class DwellingGymEnv(_GYM_BASE):
    """The single-dwelling environment.

    The reward: a callable over the ``RewardContext``, or ``None`` for
    the default, minus the step's net electric power in **kW**, converted
    once from the step dict's ``net_electric_power_w`` in **W** (a
    1 kW step rewards -1.0). A custom ``reward_fn`` reads the same
    context's watts and owns its own scale.

    The reset seed: an integer in the u64 range, a ``SeedSequence`` (its
    first 64 bits are the applied seed) or ``None`` (a random one); any
    other value, or an out-of-range integer, is refused before anything
    is touched.
    """

    observation_space: spaces.Space[np.ndarray]
    action_space: spaces.Space[np.ndarray]

    def __init__(
        self,
        config: GymDwellingConfig,
        observation_fields: Sequence[str],
        action_space_config: Mapping[str, Sequence[str]],
        reward_fn: Callable[[RewardContext], float] | None,
        episode_length: timedelta,
        field_bounds_overrides: Mapping[str, tuple[float, float]] | None = None,
    ) -> None:
        if gym is None or spaces is None:
            raise ImportError("gymnasium is required for RL environments")

        self._config = _normalize_config(config)
        self._observation_fields = validated_observation_fields(observation_fields)
        validate_reward_fn(reward_fn)
        validate_episode_length(episode_length)
        validated_bounds_overrides(field_bounds_overrides, self._observation_fields)
        self._actors = validated_config_actors(config.actors)
        self._reward_fn = reward_fn
        self._episode_length = episode_length
        self._action_layout, self._signal_type_by_equipment = sorted_action_layout(
            action_space_config
        )

        hpxml_kwargs: dict[str, Any] = {}
        if self._config.defaults is not None:
            hpxml_kwargs["defaults"] = self._config.defaults
        if self._config.sim_config is not None:
            # The whole object, so every field reaches the dwelling by
            # construction and the engine validates it.
            hpxml_kwargs["config"] = self._config.sim_config

        self._dwelling = PyDwelling.from_hpxml(
            hpxml=self._config.hpxml,
            schedule=self._config.schedule,
            weather=self._config.weather,
            **hpxml_kwargs,
        )
        self._dwelling.initialize()
        # The config's actors register before the construction snapshot:
        # the snapshot then carries their state, and every reset()'s
        # restore matches the live roster.
        for entry in self._actors:
            if entry[0] == "registry":
                _kind, actor_type, name, parameters = entry
                self._dwelling.add_actor_by_name(actor_type, name, parameters)
            else:
                self._dwelling.add_actor(entry[1])
        self._initial_snapshot = bytes(self._dwelling.save_state())
        # The episode's finished run result, `None` until a truncating step
        # finalises the run through ``finish()``.
        self._run_result: Any = None
        # The frozen observation plan, built at reset() against the built
        # dwelling (lazily here for a step before any reset): every step
        # and reset observation is read through it.
        self._plan: Any = None

        bounds = [
            observation_field_bounds(f) for f in self._observation_fields
        ]
        if field_bounds_overrides:
            for idx, field in enumerate(self._observation_fields):
                override = field_bounds_overrides.get(field)
                if override is not None:
                    bounds[idx] = (float(override[0]), float(override[1]))
        self._observation_bounds = {
            field: (float(low), float(high))
            for field, (low, high) in zip(self._observation_fields, bounds, strict=True)
        }
        obs_low = np.asarray([b[0] for b in bounds], dtype=np.float64)
        obs_high = np.asarray([b[1] for b in bounds], dtype=np.float64)
        self.observation_space = spaces.Box(
            low=obs_low,
            high=obs_high,
            shape=(len(self._observation_fields),),
            dtype=np.float64,
        )
        if not np.all(np.isfinite(obs_low)) or not np.all(np.isfinite(obs_high)):
            warnings.warn(
                "Observation space contains infinite bounds for fields: "
                + ", ".join(sorted(set(
                    f for f, (low, high) in self._observation_bounds.items()
                    if not (np.isfinite(low) and np.isfinite(high))
                ))),
                stacklevel=2,
            )

        action_low: list[float] = []
        action_high: list[float] = []
        for equipment, field in self._action_layout:
            low, high = action_bounds(self._dwelling, equipment, field)
            action_low.append(low)
            action_high.append(high)
        # Kept on the instance so _apply_action() does not reach through the
        # optional Gymnasium space object.
        self._action_low_arr = np.asarray(action_low, dtype=np.float64)
        self._action_high_arr = np.asarray(action_high, dtype=np.float64)
        self.action_space = spaces.Box(
            low=self._action_low_arr,
            high=self._action_high_arr,
            shape=(len(self._action_layout),),
            dtype=np.float64,
        )

        time_res_s: float = 60.0
        if self._config.sim_config is not None:
            time_res_s = float(self._config.sim_config.time_res)
        # The episode covers at least one step: the constructor refused a
        # non-positive episode_length, so the ceiling is never below one.
        self._max_steps = int(math.ceil(self._episode_length.total_seconds() / time_res_s))
        self._steps_elapsed: int = 0
        self._active_seed: int | None = None

    @property
    def dwelling(self) -> PyDwelling:
        """The environment's underlying dwelling: its live ``health()``
        reads at any step, its ``finish()`` result at the episode's end."""
        return self._dwelling

    @property
    def run_result(self) -> Any:
        """The finished run's ``RunResult``, once an episode has run to its
        truncation (``None`` before that, cleared on ``reset()``)."""
        return self._run_result

    def _plan_or_build(self) -> Any:
        """The frozen observation plan, built once against the built
        dwelling; an unknown field fails at the build, naming it."""
        if self._plan is None:
            self._plan = self._dwelling.observation_plan(self._observation_fields)
        return self._plan

    def _observation(self) -> np.ndarray:
        """The observation row, read through the frozen plan into a fresh
        array: the same values the batch path reads, on bits."""
        row = np.empty(len(self._observation_fields), dtype=np.float64)
        self._dwelling.observe_into(self._plan_or_build(), row)
        return row

    def _apply_action(self, action: np.ndarray) -> None:
        # Validate finiteness, discrete codes, every equipment/group signal and
        # dwelling target before clamping/counting or mutating the dwelling,
        # matching VecDwellingGymEnv and native ActionPlan atomic row validation.
        raw = [float(value) for value in action]
        dispatch = prepare_action_dispatch(
            self._dwelling,
            self._action_layout,
            self._signal_type_by_equipment,
            self._action_low_arr,
            self._action_high_arr,
            raw,
        )
        apply_action_dispatch(
            self._dwelling,
            self._action_layout,
            raw,
            dispatch,
        )

    def reset(
        self,
        *,
        seed: object = None,
        options: dict[str, Any] | None = None,
    ) -> tuple[np.ndarray, dict[str, Any]]:
        del options
        # The seed is validated first: a refusal leaves the dwelling, the
        # episode counters and the gym's own bookkeeping untouched.
        validated = validated_reset_seed(seed)
        applied_seed = (
            int.from_bytes(validated.generate_state(8, dtype=np.uint64), "little")
            if isinstance(validated, np.random.SeedSequence)
            else secrets.randbits(63)
            if validated is None
            else validated
        )
        if gym is not None:
            super().reset(seed=applied_seed)

        self._dwelling.load_state(self._initial_snapshot)
        # The reset restores the warmed-up state and reseeds the streams,
        # without rebuilding: the snapshot's converged initial condition is
        # kept, the episode's random streams are the seed's, and no
        # warm-up runs again. The explicit full rebuild is
        # `reset_with_seed`, which this path does not call.
        self._dwelling.reseed(applied_seed)
        self._steps_elapsed = 0
        self._active_seed = applied_seed
        self._run_result = None

        # The plans are frozen at reset: rebuilt against the restored
        # dwelling, so an unknown field fails here, naming it.
        self._plan = self._dwelling.observation_plan(self._observation_fields)
        obs = self._observation()
        obs_mask = ~np.isfinite(obs)
        obs_valid = np.all(np.isfinite(obs))

        global _warned_initial_nan
        if not obs_valid and not _warned_initial_nan:
            _warned_initial_nan = True
            warnings.warn(
                "Initial observation contains NaN for uninitialized fields "
                "— replace with 0.0 or mask before training.",
                stacklevel=2,
            )

        return obs, {
            "seed": applied_seed,
            "initial_observation_mask": obs_mask,
        }

    def step(
        self, action: np.ndarray
    ) -> tuple[np.ndarray, float, bool, bool, dict[str, Any]]:
        """Apply ``action``, advance one timestep, and return
        ``(obs, reward, terminated, truncated, info)``.

        ``info`` carries the same contract as the Rust ``batch_step`` fast
        path: ``"step"`` is the dwelling's ``StepResult`` for the step,
        ``"warning_count"`` (int) is always present and counts the warnings
        drained from the dwelling during the step (e.g. control signals
        rejected at dispatch time); ``"warnings"`` (list[str]) is present only
        when the count is non-zero and holds the drained messages. ``"seed"``
        is the episode's applied seed, present after any ``reset`` call
        (``reset(seed=...)`` stores the given seed, ``reset(seed=None)``
        draws a random one) and omitted on a step taken before the first
        ``reset``. Warnings
        are drained exactly once per step, so a subsequent
        ``Dwelling.take_warnings()`` will not return them again.
        """
        arr = np.asarray(action, dtype=np.float64)
        arr = np.ascontiguousarray(arr.reshape(-1))
        if arr.shape != (len(self._action_layout),):
            raise ValueError(
                f"expected action shape {(len(self._action_layout),)}, got {arr.shape}"
            )

        self._apply_action(arr)
        step_data: StepResult = self._dwelling.step()
        # The telemetry trees are built only for a reward function that
        # reads them: the default reward reads the step dict alone, and no
        # step under it pays for the dicts. The handle is captured here,
        # the same point the always-built capture used.
        telemetry: Any = (
            self._dwelling.telemetry() if self._reward_fn is not None else None
        )
        obs = self._observation()
        self._steps_elapsed += 1
        truncated = self._steps_elapsed >= self._max_steps

        # The episode's end finalises the run: the finished RunResult is
        # the episode's report surface (the health totals ride the
        # dwelling's live health()).
        if truncated and self._run_result is None:
            self._run_result = self._dwelling.finish()

        if self._reward_fn is None:
            # The batch path's default reward: the negative net electric
            # power of the step in kW, converted once from the step's
            # watts, so a trained policy's reward scale does not change.
            reward = -float(step_data["net_electric_power_w"]) / 1000.0
        else:
            reward_context = RewardContext(
                step=step_data,
                telemetry_zone=telemetry.zone(),
                telemetry_equipment=telemetry.equipment(),
                total_power_w=float(telemetry.total_power_w),
            )
            reward = float(self._reward_fn(reward_context))
        warning_count, warning_messages = drain_step_warnings(self._dwelling)
        info: dict[str, Any] = {
            "step": step_data,
            "timestep_index": self._steps_elapsed,
            "observation_bounds": self._observation_bounds,
            "initial_observation_mask": None,
            "warning_count": warning_count,
        }
        if self._active_seed is not None:
            info["seed"] = self._active_seed
        if warning_messages:
            info["warnings"] = warning_messages
        return obs, reward, False, truncated, info
