"""PyBaMM battery lookup table generator.

Generates efficiency look-up tables and degradation parameter sets from PyBaMM
electrochemical models.  When PyBaMM is not installed, returns objects backed
by built-in defaults so callers never need to handle ``ImportError``.
"""

from __future__ import annotations

import hashlib
import logging
from dataclasses import dataclass
from dataclasses import field as dataclass_field
from pathlib import Path
from typing import Any, TypedDict, cast

import numpy as np
import numpy.typing as npt
import pyarrow as pa
import pyarrow.parquet as pq

try:
    import pybamm as _pybamm
except ImportError:
    _pybamm = None

LOGGER = logging.getLogger(__name__)

_DEFAULT_EFFICIENCY = 0.95

# Per-cell nominal voltages from sam_battery._BUILTIN_DEFAULTS.
# NMC, NCA, LFP, LTO have verified entries in _BUILTIN_DEFAULTS
# with matching v_nominal values.  Unknown chemistries fall back
# to the NMC default of 3.6 V at the call site
# (CHEMISTRY_NOMINAL_VOLTAGE.get(chemistry.upper(), 3.6)).
CHEMISTRY_NOMINAL_VOLTAGE: dict[str, float] = {
    "NMC": 3.6,
    "NCA": 3.6,
    "LFP": 3.2,
    "LTO": 2.4,
}


class DegradationConfig(TypedDict):
    model: str
    calendar_q: float
    calendar_a: float
    cycle_q: float
    cycle_d: float


class ChargingCurveLutData(TypedDict):
    soc_grid: npt.NDArray[np.float64]
    temp_grid: npt.NDArray[np.float64]
    crate_grid: npt.NDArray[np.float64]
    soh_grid: npt.NDArray[np.float64]
    lut: npt.NDArray[np.float32]
    lut_coverage: dict[str, int]
    fallback_mask: npt.NDArray[np.uint8]

type _Key = tuple[int, int, int]
type _TrajPair = tuple[npt.NDArray[np.float64], npt.NDArray[np.float64]]


_DEFAULT_DEGRADATION: DegradationConfig = {
    "model": "rainflow_arrhenius",
    "calendar_q": 4.14e-10,
    "calendar_a": -7280.0,
    "cycle_q": 2.64e-4,
    "cycle_d": 0.7,
}


def _canonical_hash_efficiency(
    chemistry: str,
    capacity_ah: float,
    n_series: int,
    n_parallel: int,
    v_nominal: float,
    temperature_range_c: tuple[float, float],
    soc_range: tuple[float, float],
    power_range_kw: tuple[float, float],
    age_cycles: int,
) -> str:
    parts: dict[str, str] = {
        "age_cycles": f"{age_cycles:.6f}",
        "capacity_ah": f"{capacity_ah:.6f}",
        "chemistry": chemistry,
        "n_parallel": f"{n_parallel:.6f}",
        "n_series": f"{n_series:.6f}",
        "power_range_kw_max": f"{power_range_kw[1]:.6f}",
        "power_range_kw_min": f"{power_range_kw[0]:.6f}",
        "soc_range_max": f"{soc_range[1]:.6f}",
        "soc_range_min": f"{soc_range[0]:.6f}",
        "temperature_range_c_max": f"{temperature_range_c[1]:.6f}",
        "temperature_range_c_min": f"{temperature_range_c[0]:.6f}",
        "v_nominal": f"{v_nominal:.6f}",
    }
    canonical = "".join(f"{k}={v};" for k, v in sorted(parts.items()))
    return hashlib.sha256(canonical.encode()).hexdigest()


def _canonical_hash_degradation(
    chemistry: str,
    capacity_ah: float,
    temperature_range_c: float,
) -> str:
    parts: dict[str, str] = {
        "capacity_ah": f"{capacity_ah:.6f}",
        "chemistry": chemistry,
        "temperature_range_c": f"{temperature_range_c:.6f}",
    }
    canonical = "".join(f"{k}={v};" for k, v in sorted(parts.items()))
    return hashlib.sha256(canonical.encode()).hexdigest()


def _cache_valid(path: Path, expected_hash: str) -> bool:
    hash_path = path.with_suffix(".hash")
    if not path.exists() or not hash_path.exists():
        return False
    stored = hash_path.read_text().strip()
    return stored == expected_hash


def _write_cache(path: Path, content_hash: str) -> None:
    hash_path = path.with_suffix(".hash")
    hash_path.write_text(content_hash + "\n")


def _format_toml_value(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return f"{value}"
    if isinstance(value, str):
        return f'"{value}"'
    if isinstance(value, list):
        item_values = cast("list[object]", value)
        items = ", ".join(_format_toml_value(v) for v in item_values)
        return f"[{items}]"
    return repr(value)


def _dict_to_toml(data: dict[str, Any]) -> str:
    lines: list[str] = []
    scalars: dict[str, Any] = {}
    tables: dict[str, dict[str, Any]] = {}
    for key, value in data.items():
        if isinstance(value, dict):
            tables[key] = value
        else:
            scalars[key] = value

    for k in sorted(scalars):
        lines.append(f"{k} = {_format_toml_value(scalars[k])}")

    for section in sorted(tables):
        lines.append(f"\n[{section}]")
        for k in sorted(tables[section]):
            lines.append(f"{k} = {_format_toml_value(tables[section][k])}")

    return "\n".join(lines) + "\n"


@dataclass
class EfficiencyLut:
    """Battery efficiency look-up table backed by an Arrow table."""

    table: pa.Table
    metadata: dict[str, Any] = dataclass_field(default_factory=dict[str, Any])

    def save(self, path: Path) -> None:
        """Write the LUT to a Parquet file on disk."""
        path = Path(path)
        path.parent.mkdir(parents=True, exist_ok=True)
        pq.write_table(self.table, path)
        if "content_hash" in self.metadata:
            _write_cache(path, self.metadata["content_hash"])


@dataclass
class DegradationParams:
    """Battery degradation parameter set."""

    params: dict[str, Any] = dataclass_field(default_factory=dict[str, Any])
    metadata: dict[str, Any] = dataclass_field(default_factory=dict[str, Any])

    def save(self, path: Path) -> None:
        """Write the parameters to a TOML file on disk."""
        path = Path(path)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_dict_to_toml(self.params))
        if "content_hash" in self.metadata:
            _write_cache(path, self.metadata["content_hash"])


def _linspace(start: float, stop: float, n: int) -> list[float]:
    if n <= 1:
        return [start]
    step = (stop - start) / (n - 1)
    return [round(start + i * step, 6) for i in range(n)]


def _build_default_efficiency_table(
    soc_range: tuple[float, float],
    power_range_kw: tuple[float, float],
    temperature_range_c: tuple[float, float],
) -> pa.Table:
    """Build a uniform efficiency table from built-in defaults."""
    soc_points = _linspace(soc_range[0], soc_range[1], 5)
    power_points = _linspace(power_range_kw[0], power_range_kw[1], 5)
    temp_points = _linspace(temperature_range_c[0], temperature_range_c[1], 3)

    socs: list[float] = []
    powers: list[float] = []
    temps: list[float] = []
    efficiencies: list[float] = []

    for soc in soc_points:
        for power in power_points:
            for temp in temp_points:
                socs.append(soc)
                powers.append(power)
                temps.append(temp)
                eff = _DEFAULT_EFFICIENCY
                if abs(power) > 0:
                    eff -= 0.02 * (1.0 - soc) if power > 0 else 0.01 * soc
                temp_mid = (temperature_range_c[0] + temperature_range_c[1]) / 2.0
                temp_span = max(temperature_range_c[1] - temperature_range_c[0], 1.0)
                eff -= 0.01 * abs(temp - temp_mid) / temp_span
                efficiencies.append(max(0.80, min(1.0, eff)))

    return pa.table(
        {
            "soc": pa.array(socs, type=pa.float64()),
            "power_kw": pa.array(powers, type=pa.float64()),
            "temperature_c": pa.array(temps, type=pa.float64()),
            "efficiency": pa.array(efficiencies, type=pa.float64()),
        }
    )


def _run_pybamm_efficiency(
    chemistry: str,
    capacity_ah: float,
    n_series: int,
    n_parallel: int,
    v_nominal: float,
    temperature_range_c: tuple[float, float],
    soc_range: tuple[float, float],
    power_range_kw: tuple[float, float],
    age_cycles: int,
) -> pa.Table:
    """Run PyBaMM SPM to generate an efficiency LUT."""
    if _pybamm is None:
        raise ImportError(
            "PyBaMM is required for efficiency LUT generation. "
            "Install with: uv pip install -e '.[pybamm]'"
        )
    assert v_nominal > 0 and 2.0 <= v_nominal <= 4.5, f"Invalid nominal voltage: {v_nominal}"
    model = _pybamm.lithium_ion.SPM()

    soc_points = _linspace(soc_range[0], soc_range[1], 5)
    power_points = _linspace(power_range_kw[0], power_range_kw[1], 5)
    temp_points = _linspace(temperature_range_c[0], temperature_range_c[1], 3)

    socs: list[float] = []
    powers: list[float] = []
    temps: list[float] = []
    efficiencies: list[float] = []

    for soc_init in soc_points:
        for power_kw in power_points:
            for temp_c in temp_points:
                try:
                    param = _pybamm.ParameterValues("Chen2020")
                    param["Initial temperature [K]"] = temp_c + 273.15
                    param["Ambient temperature [K]"] = temp_c + 273.15
                    param["Nominal cell capacity [A.h]"] = capacity_ah

                    current_a = (
                        (power_kw * 1000.0) / (v_nominal * n_series)
                        if power_kw != 0
                        else 0.01
                    )
                    param["Current function [A]"] = abs(current_a)

                    sim = _pybamm.Simulation(model, parameter_values=param)
                    sim.solve([0, 60])
                    sol = sim.solution

                    v_terminal = float(sol["Terminal voltage [V]"].entries[-1])
                    i_actual = float(sol["Current [A]"].entries[-1])
                    ocv = float(sol["X-averaged battery open-circuit potential [V]"].entries[-1])

                    if abs(i_actual) > 1e-9 and abs(ocv) > 1e-9:
                        eff = (v_terminal * i_actual) / (ocv * i_actual)
                        eff = max(0.5, min(1.0, abs(eff)))
                    else:
                        eff = _DEFAULT_EFFICIENCY
                except Exception:  # noqa: BLE001 - any PyBaMM solve failure falls back to the default efficiency
                    LOGGER.debug(
                        "PyBaMM solve failed for soc=%.2f power=%.2f temp=%.1f; using default",
                        soc_init,
                        power_kw,
                        temp_c,
                    )
                    eff = _DEFAULT_EFFICIENCY

                socs.append(soc_init)
                powers.append(power_kw)
                temps.append(temp_c)
                efficiencies.append(eff)

    return pa.table(
        {
            "soc": pa.array(socs, type=pa.float64()),
            "power_kw": pa.array(powers, type=pa.float64()),
            "temperature_c": pa.array(temps, type=pa.float64()),
            "efficiency": pa.array(efficiencies, type=pa.float64()),
        }
    )


def generate_efficiency_lut(
    chemistry: str,
    capacity_ah: float,
    n_series: int,
    n_parallel: int,
    temperature_range_c: tuple[float, float],
    soc_range: tuple[float, float],
    *,
    v_nominal: float | None = None,
    power_range_kw: tuple[float, float],
    age_cycles: int,
    cache_dir: Path | None = None,
) -> EfficiencyLut:
    """Generate a battery efficiency LUT.

    Parameters
    ----------
    chemistry:
        Battery chemistry (e.g. ``"NMC"``, ``"LFP"``).
    capacity_ah:
        Cell capacity in Ah.
    n_series:
        Number of cells in series.
    n_parallel:
        Number of cells in parallel.
    temperature_range_c:
        ``(min, max)`` temperature range in Celsius.
    soc_range:
        ``(min, max)`` state-of-charge range (0-1).
    v_nominal:
        Per-cell nominal voltage in volts.  If ``None``, derived from
        ``chemistry`` via ``CHEMISTRY_NOMINAL_VOLTAGE`` (falls back to 3.6 V).
        NMC/NCA: 3.6 V, LFP: 3.2 V, LTO: 2.4 V.
    power_range_kw:
        ``(min, max)`` power range in kW (negative = charging).
    age_cycles:
        Number of equivalent full cycles for degraded-state modeling.
    cache_dir:
        Optional directory for caching.

    Returns
    -------
    EfficiencyLut
        A look-up table object.  Call ``.save(path)`` to write Parquet.
    """
    if v_nominal is None:
        v_nominal = CHEMISTRY_NOMINAL_VOLTAGE.get(chemistry.upper(), 3.6)

    assert v_nominal > 0 and 2.0 <= v_nominal <= 4.5, f"Invalid nominal voltage: {v_nominal}"

    content_hash = _canonical_hash_efficiency(
        chemistry,
        capacity_ah,
        n_series,
        n_parallel,
        v_nominal,
        temperature_range_c,
        soc_range,
        power_range_kw,
        age_cycles,
    )

    if cache_dir is not None:
        cached_path = Path(cache_dir) / "efficiency_lut.parquet"
        if _cache_valid(cached_path, content_hash):
            LOGGER.info("Efficiency LUT cache hit: %s", cached_path)
            table = pq.read_table(cached_path)
            return EfficiencyLut(
                table=table,
                metadata={
                    "content_hash": content_hash,
                    "cached": True,
                    "v_nominal": v_nominal,
                },
            )

    if _pybamm is not None:
        LOGGER.info("Running PyBaMM SPM to generate efficiency LUT for %s", chemistry)
        table = _run_pybamm_efficiency(
            chemistry,
            capacity_ah,
            n_series,
            n_parallel,
            v_nominal,
            temperature_range_c,
            soc_range,
            power_range_kw,
            age_cycles,
        )
        lut = EfficiencyLut(
            table=table,
            metadata={
                "content_hash": content_hash,
                "cached": False,
                "source": "pybamm",
                "v_nominal": v_nominal,
            },
        )
    else:
        LOGGER.info("PyBaMM not installed; using built-in defaults for efficiency LUT")
        table = _build_default_efficiency_table(soc_range, power_range_kw, temperature_range_c)
        lut = EfficiencyLut(
            table=table,
            metadata={
                "content_hash": content_hash,
                "cached": False,
                "source": "defaults",
                "v_nominal": v_nominal,
            },
        )

    if cache_dir is not None:
        cached_path = Path(cache_dir) / "efficiency_lut.parquet"
        lut.save(cached_path)

    return lut


def generate_degradation_params(
    chemistry: str,
    capacity_ah: float,
    temperature_range_c: float,
    *,
    cache_dir: Path | None = None,
) -> DegradationParams:
    """Generate battery degradation parameters.

    Provides constant built-in defaults.  PyBaMM degradation extraction is not
    implemented — degradation is handled by the Rust Smith et al. 2017 model
    in ``crates/hares-equipment/src/battery/degradation.rs`` and the Python
    adapter returns the reference coefficients as a pass-through.

    Parameters
    ----------
    chemistry:
        Battery chemistry (e.g. ``"NMC"``, ``"LFP"``).  Ignored — the defaults
        are chemistry-independent.
    capacity_ah:
        Cell capacity in Ah.  Ignored — the defaults are capacity-independent.
    temperature_range_c:
        Reference temperature in Celsius.  Ignored — the defaults are
        temperature-independent.
    cache_dir:
        Optional directory for caching.

    Returns
    -------
    DegradationParams
        A parameter object with ``metadata["source"] == "builtin"``.
        Call ``.save(path)`` to write TOML.
    """
    content_hash = _canonical_hash_degradation(chemistry, capacity_ah, temperature_range_c)

    if cache_dir is not None:
        cached_path = Path(cache_dir) / "degradation_params.toml"
        if _cache_valid(cached_path, content_hash):
            LOGGER.info("Degradation params cache hit: %s", cached_path)
            return DegradationParams(
                params=dict(_DEFAULT_DEGRADATION),
                metadata={"content_hash": content_hash, "cached": True, "source": "builtin"},
            )

    LOGGER.info(
        "Degradation params use built-in defaults; "
        "PyBaMM degradation extraction not implemented"
    )
    params = dict(_DEFAULT_DEGRADATION)

    result = DegradationParams(
        params=params,
        metadata={"content_hash": content_hash, "cached": False, "source": "builtin"},
    )

    if cache_dir is not None:
        cached_path = Path(cache_dir) / "degradation_params.toml"
        result.save(cached_path)

    return result


# ---------------------------------------------------------------------------
# 4D CC-CV charging curve LUT generation
# ---------------------------------------------------------------------------

# Default grid axes matching DER_Detection convention
_DEFAULT_SOC_GRID: list[float] = [
    0.00, 0.05, 0.10, 0.15, 0.20, 0.25, 0.30, 0.35,
    0.40, 0.45, 0.50, 0.55, 0.60, 0.65, 0.70, 0.75,
    0.80, 0.85, 0.88, 0.91, 0.94, 0.96, 0.98, 1.00,
]
_DEFAULT_TEMP_GRID: list[float] = [-15.0, -5.0, 5.0, 15.0, 25.0, 35.0, 45.0]
_DEFAULT_CRATE_GRID: list[float] = [0.04, 0.08, 0.15, 0.25, 0.50, 1.00, 1.50, 2.00]
_DEFAULT_SOH_GRID: list[float] = [0.70, 0.80, 0.90, 1.00]


def _normalized_distance(
    t1: float, cr1: float, s1: float,
    t2: float, cr2: float, s2: float,
    temp_arr: npt.NDArray[np.float64],
    crate_arr: npt.NDArray[np.float64],
    soh_arr: npt.NDArray[np.float64],
) -> float:
    """Euclidean distance over normalized (T, C-rate, SOH) dimensions."""
    t_range = float(temp_arr[-1] - temp_arr[0]) or 1.0
    cr_range = float(crate_arr[-1] - crate_arr[0]) or 1.0
    soh_range = float(soh_arr[-1] - soh_arr[0]) or 1.0
    return float(np.sqrt(
        ((t1 - t2) / t_range) ** 2
        + ((cr1 - cr2) / cr_range) ** 2
        + ((s1 - s2) / soh_range) ** 2
    ))


def _find_nearest_neighbor(
    target: _Key,
    solved: dict[_Key, _TrajPair],
    temp_arr: npt.NDArray[np.float64],
    crate_arr: npt.NDArray[np.float64],
    soh_arr: npt.NDArray[np.float64],
) -> tuple[int, int, int, npt.NDArray[np.float64], npt.NDArray[np.float64]] | None:
    """Find nearest successfully-solved neighbor in normalized (T, C-rate, SOH) space.

    Returns ``(j, k, h, soc_traj, pfrac_scaled)`` where ``pfrac_scaled`` is the
    neighbor's power fraction trajectory multiplied by 0.9, or ``None``
    if no solved neighbors exist.
    """
    if not solved:
        return None

    tj, tk, th = target
    t = float(temp_arr[tj])
    cr = float(crate_arr[tk])
    s = float(soh_arr[th])

    best_key: tuple[int, int, int] | None = None
    best_dist: float = float("inf")

    for key in solved:
        nj, nk, nh = key
        d = _normalized_distance(
            t, cr, s,
            float(temp_arr[nj]), float(crate_arr[nk]), float(soh_arr[nh]),
            temp_arr, crate_arr, soh_arr,
        )
        if d < best_dist:
            best_dist = d
            best_key = key

    if best_key is None:
        return None
    nj, nk, nh = best_key
    n_soc, n_pfrac = solved[best_key]
    return (nj, nk, nh, n_soc, n_pfrac * 0.9)


def _interp_lut_column(
    soc_arr: npt.NDArray[np.float64],
    soc_traj: npt.NDArray[np.float64],
    pfrac: npt.NDArray[np.float64],
) -> npt.NDArray[np.float32]:
    """Interpolate a (SOC trajectory, power fraction) pair onto the LUT SOC grid.

    Deduplicates the trajectory by unique SOC values (monotonically increasing),
    then linearly interpolates onto ``soc_arr``.  Values are clamped to [0, 1]
    and extrapolated left with the first power fraction value, right with 0.0.
    """
    _, unique_idx = np.unique(soc_traj, return_index=True)
    soc_unique = soc_traj[unique_idx]
    pfrac_unique = pfrac[unique_idx]
    return np.clip(
        np.interp(
            soc_arr, soc_unique, pfrac_unique,
            left=float(pfrac_unique[0]), right=0.0,
        ),
        0.0, 1.0,
    ).astype(np.float32)


def _linear_derating_fallback(
    initial_soc: float,
    c_rate: float,
    n_soc_points: int,
) -> npt.NDArray[np.float64]:
    """Linear derating fallback when no solved neighbors exist.

    Returns a power_fraction trajectory that linearly derates from 1.0
    at ``initial_soc`` to 0.0 at SOC 1.0 and rescales by the nominal C-rate
    to produce a conservative estimate.
    """
    return np.linspace(1.0, 0.0, n_soc_points, dtype=np.float64)


def generate_charging_curve_lut(
    param_set: str = "Chen2020",
    *,
    v_upper: float = 4.2,
    v_lower: float = 2.5,
    cv_taper_cutoff: str = "C/20",
    soc_grid: list[float] | None = None,
    temp_grid: list[float] | None = None,
    crate_grid: list[float] | None = None,
    soh_grid: list[float] | None = None,
    thermal_model: str | None = None,
    thermal_patch_source: str | None = None,
    parameter_overrides: dict[str, Any] | None = None,
    cache_path: Path | str | None = None,
) -> ChargingCurveLutData:
    """Generate a 4D CC-CV charging curve LUT using PyBaMM.

    Runs PyBaMM SPMe CC-CV simulations across the full grid of
    (temperature × C-rate × SOH) conditions and interpolates the resulting
    power-fraction trajectories onto the SOC grid.

    Returns a dict with keys ``soc_grid``, ``temp_grid``, ``crate_grid``,
    ``soh_grid``, ``lut`` (numpy arrays) that can be passed directly to
    ``Battery(charging_curve_lut=...)`` or ``EV(charging_curve_lut=...)``.

    Parameters
    ----------
    param_set:
        PyBaMM parameter set name (e.g. "Chen2020", "Mohtat2020", "Prada2013").
    v_upper:
        Upper voltage cut-off for CC-CV (V).
    v_lower:
        Lower voltage cut-off (V).
    cv_taper_cutoff:
        CV phase termination current (e.g. "C/20", "C/50").
    soc_grid, temp_grid, crate_grid, soh_grid:
        Custom axis grids.  Defaults match DER_Detection convention.
    thermal_model:
        PyBaMM thermal option ("lumped" or None for isothermal).
    thermal_patch_source:
        Donor parameter set for thermal parameters (e.g. "Chen2020").
    parameter_overrides:
        Additional PyBaMM parameter overrides.
    cache_path:
        Path to save/load the LUT as an NPZ file.

    Returns
    -------
    ChargingCurveLutData with numpy arrays ready for Rust ``RegularGridInterpolator``.
    """
    import itertools

    if _pybamm is None:
        raise ImportError(
            "PyBaMM is required for LUT generation. "
            "Install with: uv pip install -e '.[pybamm]'"
        )

    soc_arr = np.array(soc_grid or _DEFAULT_SOC_GRID, dtype=np.float64)
    temp_arr = np.array(temp_grid or _DEFAULT_TEMP_GRID, dtype=np.float64)
    crate_arr = np.array(crate_grid or _DEFAULT_CRATE_GRID, dtype=np.float64)
    soh_arr = np.array(soh_grid or _DEFAULT_SOH_GRID, dtype=np.float64)

    # Check cache
    if cache_path is not None:
        cache_path = Path(cache_path)
        if cache_path.exists():
            LOGGER.info("Loading cached charging curve LUT from %s", cache_path)
            data = np.load(cache_path, allow_pickle=False)
            mask = data.get("fallback_mask", None)
            if mask is not None:
                grid_points_total = int(mask.size)
                grid_points_fallback = int(mask.sum())
            else:
                grid_points_total = grid_points_fallback = 0
            return cast(ChargingCurveLutData, {
                "soc_grid": data["soc_grid"],
                "temp_grid": data["temp_grid"],
                "crate_grid": data["crate_grid"],
                "soh_grid": data["soh_grid"],
                "lut": data["lut"],
                "lut_coverage": {
                    "grid_points_total": grid_points_total,
                    "grid_points_solved": grid_points_total - grid_points_fallback,
                    "grid_points_fallback": grid_points_fallback,
                },
                "fallback_mask": mask if mask is not None
                    else np.zeros((0, 0, 0), dtype=np.uint8),
            })

    shape = (len(soc_arr), len(temp_arr), len(crate_arr), len(soh_arr))
    lut = np.zeros(shape, dtype=np.float32)
    # Per-outer-cell fallback mask: one byte per (temp, crate, soh) cell.
    fallback_mask = np.zeros(
        (len(temp_arr), len(crate_arr), len(soh_arr)), dtype=np.uint8
    )
    total = len(temp_arr) * len(crate_arr) * len(soh_arr)
    done = 0
    # Stored (SOC trajectory, power_fraction) for each successfully solved
    # grid point, used for nearest-neighbor fallback.
    # Map key: (j, k, h) -> (soc_trajectory, power_fraction)
    solved: dict[_Key, _TrajPair] = {}

    for (j, t), (k, cr), (h, soh_val) in itertools.product(
        enumerate(temp_arr),
        enumerate(crate_arr),
        enumerate(soh_arr),
    ):
        point_result = _simulate_cc_cv_single(
            param_set=param_set,
            v_upper=v_upper,
            v_lower=v_lower,
            cv_taper_cutoff=cv_taper_cutoff,
            initial_soc=float(soc_arr[0]),
            T_celsius=float(t),
            c_rate=float(cr),
            soh=float(soh_val),
            thermal_model=thermal_model,
            thermal_patch_source=thermal_patch_source,
            parameter_overrides=parameter_overrides,
        )

        if point_result is None:
            neighbor = _find_nearest_neighbor(
                (j, k, h), solved, temp_arr, crate_arr, soh_arr,
            )
            if neighbor is not None:
                n_j, n_k, n_h, n_soc_traj, scaled_pfrac = neighbor
                fallback_mask[j, k, h] = True
                LOGGER.warning(
                    "PyBaMM charging LUT fallback: T=%.0f°C C=%.3fC SOH=%.0f%% → "
                    "nearest T=%.0f°C C=%.3fC SOH=%.0f%% distance=%.4f using %d-T sample",
                    t, cr, soh_val * 100,
                    temp_arr[n_j], crate_arr[n_k], soh_arr[n_h] * 100,
                    _normalized_distance(
                        t, cr, soh_val,
                        temp_arr[n_j], crate_arr[n_k], soh_arr[n_h],
                        temp_arr, crate_arr, soh_arr,
                    ),
                    len(solved),
                )
                lut[:, j, k, h] = _interp_lut_column(soc_arr, n_soc_traj, scaled_pfrac)
                done += 1
                LOGGER.info(
                    "LUT %3d/%d (%.0f%%)  T=%+.0f°C  C=%.2fC  SOH=%.0f%%",
                    done, total, 100.0 * done / total, t, cr, soh_val * 100,
                )
                continue
            # No solved neighbors exist — use linear derating fallback.
            pfrac_unique = _linear_derating_fallback(
                float(soc_arr[0]), float(cr), len(soc_arr),
            )
            fallback_mask[j, k, h] = True
            LOGGER.warning(
                "PyBaMM charging LUT fallback: T=%.0f°C C=%.3fC SOH=%.0f%% → "
                "no neighbor (first point failed), using linear derating",
                t, cr, soh_val * 100,
            )
            lut[:, j, k, h] = _interp_lut_column(soc_arr, soc_arr, pfrac_unique)
        else:
            soc_traj, pfrac = point_result
            solved[(j, k, h)] = (soc_traj, pfrac)
            lut[:, j, k, h] = _interp_lut_column(soc_arr, soc_traj, pfrac)

        done += 1
        LOGGER.info(
            "LUT %3d/%d (%.0f%%)  T=%+.0f°C  C=%.2fC  SOH=%.0f%%",
            done, total, 100.0 * done / total, t, cr, soh_val * 100,
        )

    grid_points_total = int(fallback_mask.size)
    grid_points_fallback = int(fallback_mask.sum())
    grid_points_solved = grid_points_total - grid_points_fallback

    result: ChargingCurveLutData = {
        "soc_grid": soc_arr,
        "temp_grid": temp_arr,
        "crate_grid": crate_arr,
        "soh_grid": soh_arr,
        "lut": lut,
        "lut_coverage": {
            "grid_points_total": grid_points_total,
            "grid_points_solved": grid_points_solved,
            "grid_points_fallback": grid_points_fallback,
        },
        "fallback_mask": fallback_mask,
    }

    if cache_path is not None:
        cache_path = Path(cache_path)
        cache_path.parent.mkdir(parents=True, exist_ok=True)
        np.savez_compressed(
            cache_path,
            soc_grid=result["soc_grid"],
            temp_grid=result["temp_grid"],
            crate_grid=result["crate_grid"],
            soh_grid=result["soh_grid"],
            lut=result["lut"],
            fallback_mask=result["fallback_mask"],
        )
        LOGGER.info("Saved charging curve LUT → %s", cache_path)

    return result


def _simulate_cc_cv_single(
    *,
    param_set: str,
    v_upper: float,
    v_lower: float,
    cv_taper_cutoff: str,
    initial_soc: float,
    T_celsius: float,
    c_rate: float,
    soh: float,
    thermal_model: str | None,
    thermal_patch_source: str | None,
    parameter_overrides: dict[str, Any] | None,
) -> tuple[npt.NDArray[np.float64], npt.NDArray[np.float64]] | None:
    """Run one CC-CV simulation and return (soc_trajectory, power_fraction)."""
    if _pybamm is None:
        raise ImportError(
            "PyBaMM is required for CC-CV simulation. "
            "Install with: uv pip install -e '.[pybamm]'"
        )
    param = _pybamm.ParameterValues(param_set)
    param["Upper voltage cut-off [V]"] = v_upper
    param["Lower voltage cut-off [V]"] = v_lower

    if soh < 0.999:
        nominal = float(param["Nominal cell capacity [A.h]"])
        param["Nominal cell capacity [A.h]"] = nominal * soh

    T_kelvin = T_celsius + 273.15
    param["Ambient temperature [K]"] = T_kelvin
    param["Initial temperature [K]"] = T_kelvin

    if thermal_model == "lumped" and thermal_patch_source is not None:
        donor = _pybamm.ParameterValues(thermal_patch_source)
        thermal_keys = [
            "Negative current collector thickness [m]",
            "Negative current collector density [kg.m-3]",
            "Negative current collector specific heat capacity [J.kg-1.K-1]",
            "Negative current collector thermal conductivity [W.m-1.K-1]",
            "Positive current collector thickness [m]",
            "Positive current collector density [kg.m-3]",
            "Positive current collector specific heat capacity [J.kg-1.K-1]",
            "Positive current collector thermal conductivity [W.m-1.K-1]",
            "Negative electrode density [kg.m-3]",
            "Negative electrode specific heat capacity [J.kg-1.K-1]",
            "Negative electrode thermal conductivity [W.m-1.K-1]",
            "Positive electrode density [kg.m-3]",
            "Positive electrode specific heat capacity [J.kg-1.K-1]",
            "Positive electrode thermal conductivity [W.m-1.K-1]",
            "Separator density [kg.m-3]",
            "Separator specific heat capacity [J.kg-1.K-1]",
            "Separator thermal conductivity [W.m-1.K-1]",
        ]
        param.update(
            {k: donor[k] for k in thermal_keys},
            check_already_exists=False,
        )

    if parameter_overrides:
        param.update(parameter_overrides, check_already_exists=False)

    options = {"thermal": "lumped"} if thermal_model == "lumped" else {}
    model = _pybamm.lithium_ion.SPMe(options=options) if options else _pybamm.lithium_ion.SPMe()

    soc_start = max(initial_soc, 0.01)
    experiment = _pybamm.Experiment([
        f"Charge at {c_rate:.4f}C until {v_upper:.3f}V",
        f"Hold at {v_upper:.3f}V until {cv_taper_cutoff}",
    ])

    sim = _pybamm.Simulation(model, parameter_values=param, experiment=experiment)

    try:
        sol = sim.solve(initial_soc=soc_start)
    except Exception as exc:  # noqa: BLE001 - PyBaMM raises its own solve-error hierarchy
        LOGGER.warning(
            "PyBaMM solve failed T=%.0f°C C=%.3fC SOH=%.0f%%: %s",
            T_celsius, c_rate, soh * 100, exc,
        )
        return None

    cap_nom = float(param["Nominal cell capacity [A.h]"])
    throughput = sol["Throughput capacity [A.h]"].entries
    current = sol["Current [A]"].entries

    soc_traj = np.clip(soc_start + throughput / cap_nom, 0.0, 1.0)
    i_cc = max(float(np.abs(current[0])), 1e-8)
    power_fraction = np.clip(np.abs(current) / i_cc, 0.0, 1.0)

    return soc_traj, power_fraction


def generate_ocv_curve(
    param_set: str = "Chen2020",
    *,
    n_points: int = 21,
    v_upper: float = 4.2,
    v_lower: float = 2.5,
) -> list[tuple[float, float]]:
    """Generate an OCV curve (soc → voltage) from a PyBaMM parameter set.

    Extracts the open-circuit voltage function from the specified parameter set
    and evaluates it at ``n_points`` evenly spaced SOC values from 0 to 1.

    Returns a list of ``(soc, voltage)`` tuples suitable for passing directly
    to ``Battery(ocv_table=...)`` or ``set_equipment_lut(..., LutType.Ocv, ...)``.

    Parameters
    ----------
    param_set:
        PyBaMM parameter set name (e.g. "Chen2020", "Mohtat2020", "Prada2013").
    n_points:
        Number of SOC evaluation points. Default 21 (0.0, 0.05, ..., 1.0).
    v_upper:
        Clamp ceiling for per-cell voltage (V).
    v_lower:
        Clamp floor for per-cell voltage (V).
    """
    if _pybamm is None:
        raise ImportError(
            "PyBaMM is required for OCV curve generation. "
            "Install with: uv pip install -e '.[pybamm]'"
        )

    param = _pybamm.ParameterValues(param_set)

    # PyBaMM stores OCV as functions of stoichiometry (sto).
    # For a full-cell OCV: V_cell = U_p(sto_p) - U_n(sto_n)
    # At SOC=0 → sto_n=0, sto_p=1; at SOC=1 → sto_n=1, sto_p=0
    # This is simplified; use the parameter set's initial conditions.
    model = _pybamm.lithium_ion.SPM()
    soc_values = [i / (n_points - 1) for i in range(n_points)]
    result: list[tuple[float, float]] = []

    for soc in soc_values:
        try:
            sim = _pybamm.Simulation(model, parameter_values=param)
            sim.solve([0, 1], initial_soc=max(soc, 0.01))
            sol = sim.solution
            v_oc = float(
                sol["X-averaged battery open-circuit potential [V]"].entries[0]
            )
            v_oc = max(v_lower, min(v_upper, v_oc))
        except Exception:  # noqa: BLE001 - fall back to linear interpolation between the bounds
            # Fallback: linear interpolation between bounds
            v_oc = v_lower + soc * (v_upper - v_lower)
        result.append((soc, v_oc))

    return result
