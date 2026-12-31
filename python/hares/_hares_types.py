"""Runtime TypedDicts for the dict shapes the ``_hares`` extension returns.

The compiled ``_hares`` module is a Rust extension and cannot carry
TypedDicts, so the shape declarations live here and ``_hares.pyi`` imports
them instead of re-declaring them (keeping the stub from drifting from the
runtime shapes). The gym layer's per-step ``info`` payload (``StepInfo``)
lives here too so ``hares.rl`` can re-export it.

``StepResult`` uses PEP 728's ``extra_items``, which needs
``typing_extensions.TypedDict`` on the supported Pythons (the stdlib
implementation only gained it in 3.14). Annotations are evaluated eagerly
(no PEP 563 postpone) so ``NotRequired`` keys resolve correctly in the
runtime's ``__required_keys__``/``__optional_keys__``.
"""

import datetime
from typing import Any, Literal, NotRequired, Protocol

import numpy as np
from typing_extensions import TypedDict

PhysicsProfileName = Literal["accurate", "fast"]
SpaceKindName = Literal["indoor", "attic", "garage", "foundation"]
ConditioningName = Literal["conditioned", "unconditioned"]
ZoneRoleName = Literal[
    "Indoor", "Garage", "Basement", "Attic", "Crawlspace", "Outdoor"
]


class ZoneInfoDict(TypedDict):
    """One dwelling zone in the ``Dwelling.zones`` read-back.

    Entries are ordered by ascending ``id``. ``display_name`` is the
    canonical label the step dictionaries and output columns use (legacy
    single-zone labels ``Indoor``, ``Attic``, ``Zone_N``; multi-zone unique
    display name or canonical key). ``legacy_alias`` is the zone's primary
    legacy routing alias where one applies (for example ``Indoor`` or
    ``Basement``), ``None`` for a floating unconditioned indoor zone.
    """

    id: int
    key: str
    display_name: str
    kind: SpaceKindName
    conditioning: ConditioningName
    floor_area_m2: float | None
    volume_m3: float
    legacy_alias: ZoneRoleName | None


class ZoneManifestSetpointsDict(TypedDict):
    """Optional nested per-zone setpoint block of a zone manifest."""

    heating_c: NotRequired[float | None]
    cooling_c: NotRequired[float | None]


class ZoneManifestZoneDict(TypedDict):
    """One zone declared by a canonical ``ZoneManifest`` sidecar."""

    key: str
    conditioning: ConditioningName
    kind: NotRequired[SpaceKindName]
    display_name: NotRequired[str | None]
    floor_area_m2: NotRequired[float | None]
    volume_m3: NotRequired[float | None]
    height_m: NotRequired[float | None]
    residual_partition_mass_area_m2: NotRequired[float | None]
    infiltration_weight: NotRequired[float | None]
    heating_setpoint_c: NotRequired[float | None]
    cooling_setpoint_c: NotRequired[float | None]
    setpoints: NotRequired[ZoneManifestSetpointsDict | None]
    ventilation_flow_m3_s: NotRequired[float | None]
    ventilation_schedule_column: NotRequired[str | None]


class ZoneManifestMaterialLayerDict(TypedDict):
    """One opaque layer of a manifest partition construction."""

    thickness_m: float
    conductivity_w_m_k: float
    density_kg_m3: NotRequired[float]
    specific_heat_j_kg_k: NotRequired[float]


class ZoneManifestPartitionDict(TypedDict):
    """One explicit two-sided interior partition between two zones."""

    zone_a: str
    zone_b: str
    area_m2: float
    id: NotRequired[str | None]
    azimuth_deg: NotRequired[float | None]
    construction: NotRequired[str | None]
    r_value_m2_k_w: NotRequired[float | None]
    material_layers: NotRequired[list[ZoneManifestMaterialLayerDict]]
    solar_absorptance: NotRequired[float | None]
    emittance: NotRequired[float | None]


class ZoneManifestDoorwayDict(TypedDict):
    """One doorway or open partition between two zones."""

    connection_id: str
    zone_a: str
    zone_b: str
    width_m: float
    height_m: float
    discharge_coeff: NotRequired[float]
    open_fraction: NotRequired[float | None]
    schedule_column: NotRequired[str | None]
    schedule: NotRequired[dict[str, object] | None]
    permanent_opening: NotRequired[bool]
    sizing_open_fraction: NotRequired[float | None]
    door_id: NotRequired[str | None]


class ZoneManifestHvacBindingDict(TypedDict):
    """One explicit equipment-to-zone HVAC binding."""

    equipment: str
    zone_key: str
    heating_setpoint_c: NotRequired[float | None]
    cooling_setpoint_c: NotRequired[float | None]


class ZoneManifestOccupancyDict(TypedDict):
    """One explicit occupancy assignment for a zone."""

    zone_key: str
    share: float
    schedule_column: NotRequired[str | None]


class ZoneManifestZoneLoadDict(TypedDict):
    """One explicit zone-heat load binding for a named load."""

    load: str
    zone_key: str


class ZoneManifestDict(TypedDict):
    """The canonical multi-zone manifest (``schema_version = 1``).

    Accepted by ``DwellingConfig``, ``Dwelling.from_hpxml``, and
    ``DwellingBlueprint.from_hpxml`` as an alternative to a manifest file
    path or inline TOML/JSON text. Unknown keys fail closed with
    ``HaresConfigError``.
    """

    schema_version: int
    apportion_by_floor_area: NotRequired[bool]
    zones: NotRequired[list[ZoneManifestZoneDict]]
    partitions: NotRequired[list[ZoneManifestPartitionDict]]
    doorways: NotRequired[list[ZoneManifestDoorwayDict]]
    hvac_bindings: NotRequired[list[ZoneManifestHvacBindingDict]]
    occupancy: NotRequired[list[ZoneManifestOccupancyDict]]
    zone_loads: NotRequired[list[ZoneManifestZoneLoadDict]]


class StepResult(TypedDict, extra_items=float):
    """Result from ``Dwelling.step()``.

    Zone temperatures are flattened as ``"Temperature - {label} (C)"`` using
    the dwelling-owned ZoneMap labels: single-zone labels stay
    ``"Temperature - Indoor (C)"``, ``"Temperature - Attic (C)"``, and
    ``"Temperature - Zone_N (C)"``; multi-zone labels use the zone's unique
    display name or canonical zone key. The dynamic per-zone keys are covered
    by the ``extra_items`` entry, so every dynamic temperature value is a float.
    """

    timestamp: datetime.datetime
    net_electric_power_w: float
    hvac_heating_w: float
    hvac_cooling_w: float
    gas_power_w: float

class SteppableStepResult(StepResult):
    reactive_power_var: NotRequired[float]

class FleetStepEntry(TypedDict):
    """Single per-dwelling entry returned by ``SteppableFleet.step()``."""

    ok: bool
    bldg_id: int
    result: NotRequired[SteppableStepResult]
    error: NotRequired[str]

class FleetStepError(TypedDict):
    """One failed dwelling or observation from ``SteppableFleet.step_into_buffers``.

    ``dwelling_index`` and ``bldg_id`` identify the home, ``error`` carries the
    failure's own message, ``skipped`` is ``True`` when an earlier permanent
    failure skipped the home, and ``observation_index`` names the output whose
    observation failed (``None`` for a step failure).
    """

    dwelling_index: int
    bldg_id: int
    error: str
    skipped: bool
    observation_index: int | None

class SteppableBuildError(TypedDict):
    bldg_id: int
    error: str

class ActorTimingSummary(TypedDict):
    """One registered actor's run-total scheduler-entry time.

    ``total_s`` is the actor's share of the summary's ``actors_s`` phase
    (the interest filter, ``decide()`` and the health check), ``calls`` the
    number of ``decide()`` invocations the interest filter made. Entries
    appear in registration order.
    """

    name: str
    total_s: float
    calls: int

class ProfilingSummary(TypedDict):
    """Per-phase wall-clock split returned by ``Dwelling.profiling_summary()``.

    Seconds per phase, plus the process memory high-water mark, the
    hot-path allocation counters (each ``None`` when no measurement is
    available: the extension does not install the counting allocator),
    ``finish_s`` (the run's finalisation time, ``None`` until the run's
    finalising call has run), and ``per_actor``: the run's per-actor
    totals, one entry per registered actor in registration order.
    """

    environment_s: float
    control_s: float
    ideal_capacity_s: float
    actors_s: float
    dispatch_s: float
    equipment_s: float
    envelope_s: float
    invariants_s: float
    state_snapshot_s: float
    output_s: float
    accounting_s: float
    step_total_s: float
    finish_s: float | None
    memory_high_water_kb: int | None
    hot_path_allocations: int | None
    hot_path_alloc_violations: int | None
    per_actor: list[ActorTimingSummary]

class StepInfo(TypedDict):
    """Per-step ``info`` payload for :class:`hares.rl.DwellingGymEnv`.

    ``warning_count`` and ``warnings`` follow the same contract as the Rust
    ``batch_step`` fast path: ``warning_count`` (int) is always present and
    counts the warnings drained from the dwelling during the step (e.g.
    control signals rejected at dispatch time); ``warnings`` (list[str]) is
    present only when the count is non-zero and holds the drained messages.
    ``seed`` is the episode's applied seed, present after any ``reset``
    call (``reset(seed=...)`` stores the given seed, ``reset(seed=None)``
    draws a random one) and omitted on a step taken before the first
    ``reset``. Warnings are drained exactly once per step, so a subsequent
    ``Dwelling.take_warnings()`` will not return them again.
    """

    seed: NotRequired[int]
    timestep_index: int
    step: dict[str, Any]
    observation_bounds: dict[str, tuple[float, float]]
    initial_observation_mask: np.ndarray | None
    warning_count: int
    warnings: NotRequired[list[str]]

class LutRowRefDict(TypedDict):
    """One ``Envelope Boundary Types.csv`` row's identity.

    ``csv_line`` is the 1-based physical line in the construction table and
    ``assembly_r_value_m2_k_w`` is the row's material-only assembly R value
    in m^2*K/W. Carried by ``ResolvedLutDict.row`` on a boundary's ``"lut"``
    provenance.
    """

    csv_line: int
    boundary_name: str
    boundary_type: str
    assembly_r_value_m2_k_w: float

class LutFilterOutcomeDict(TypedDict):
    """What one supplied construction filter did to the candidate rows.

    ``status`` is ``"matched"`` (the filter narrowed the candidates),
    ``"column_unused"`` (no candidate carried the column) or ``"no_match"``
    (no candidate carried the requested value); ``value`` is the supplied or
    requested value in every case.
    """

    column: Literal["construction_type", "finish_type", "insulation_details"]
    status: Literal["matched", "column_unused", "no_match"]
    value: str

class ResolvedLutDict(TypedDict):
    """The envelope LUT provenance of one resolved boundary.

    ``row`` is the selected construction-table row, ``selection`` is how the
    winner was chosen, and ``filter_outcomes`` is what each supplied filter
    did, in application order. Read from ``Dwelling.resolved_model()`` and
    ``DwellingBlueprint.validate()`` under a boundary's ``"lut"`` key, or
    ``None`` when the boundary selected no LUT row (fenestration, slab,
    explicit material layers, an absent LUT, or a relaxed unknown/unresolved
    boundary-name fallback). Relaxed filter misses, ambiguity, and high-R
    minimal fallbacks still select a row and return populated provenance.
    """

    row: LutRowRefDict
    selection: Literal[
        "exact_single_row",
        "overlay_last_row",
        "nearest_r",
        "ambiguous_last_row",
        "ambiguous_r_tie",
        "high_r_minimal_fallback",
    ]
    filter_outcomes: list[LutFilterOutcomeDict]

class ResolvedOpeningDict(TypedDict):
    """One resolved AFN aperture in the natural-ventilation read-back.

    ``openable_area_m2`` is the sash area before the runtime open fraction,
    ``z_bot_m`` the sill elevation above the zone reference, and
    ``side_ratio`` the facade width over adjacent wall width the pressure
    coefficient reads. ``height_source`` is ``"overhang"`` when the window's
    declared overhang distances set the height, ``"configured"`` when an explicit
    configuration value (such as a synthetic TOML window's ``height_m``) set
    it, and ``"default"`` when the OpenStudio-HPXML 4 ft default stood in;
    ``side_ratio_source`` is ``"gross_wall_area"`` when the gross exterior
    wall-area ratio set it and ``"fallback"`` when facade or orthogonal wall
    geometry was unavailable.
    """

    azimuth_deg: float
    openable_area_m2: float
    height_m: float
    height_source: Literal["overhang", "configured", "default"]
    z_bot_m: float
    side_ratio: float
    side_ratio_source: Literal["gross_wall_area", "fallback"]
    discharge_coefficient: float

class ResolvedOverhangDict(TypedDict):
    """One resolved window's geometric overhang, in SI units.

    Read from ``Dwelling.resolved_model()["windows"][i]["overhang"]``, or
    ``None`` when the window is unshaded. ``sky_dome_factor`` is the exact 2D
    diffuse sky-dome view factor in ``(0, 1]`` that the window's exterior
    longwave correction scales by.
    """

    depth_m: float
    top_offset_m: float
    height_m: float
    sky_dome_factor: float


NaturalVentilationModeName = Literal[
    "automatic_comfort", "scheduled", "forced_open", "no_vent"
]

NaturalVentilationScheduleKindName = Literal[
    "daily profile", "column reference", "solar aware", "time windows"
]

class ResolvedNaturalVentilationDict(TypedDict):
    """The resolved AFN natural-ventilation configuration and apertures.

    Read from ``Dwelling.resolved_model()`` under the ``"natural_ventilation"``
    key, or ``None`` when the dwelling has no operable windows and no explicit
    ``no_vent`` override. ``mode`` is the control mode, ``terrain`` the terrain
    class driving the local wind profile, and the scalar fields are the runtime
    configuration the natural-ventilation model applies (all SI units: areas in
    m^2, temperatures in C, humidity ratios in kg/kg, ``max_ach`` in 1/h).
    ``t_base_c`` is non-``None`` only in ``automatic_comfort``; the temperature
    and humidity cutoffs are ``None`` when the policy declares none, and
    ``schedule_kind`` names the stateless schedule's kind (``None`` when the
    policy reads no schedule).
    """

    mode: NaturalVentilationModeName
    terrain: Literal["rural", "suburban", "urban"]
    open_fraction: float
    close_on_hvac: bool
    t_base_c: float | None
    min_outdoor_temp_c: float | None
    max_outdoor_temp_c: float | None
    max_outdoor_humidity_ratio: float | None
    max_ach: float
    schedule_kind: NaturalVentilationScheduleKindName | None
    openings: list[ResolvedOpeningDict]


class ResolvedPhysicsDict(TypedDict):
    """The built solver's effective physics read-back.

    Read from ``Dwelling.resolved_model()["physics"]`` and
    ``DwellingBlueprint.validate()["physics"]``. ``profile`` is the effective
    identity: the configured ``"accurate"`` (default) or the explicitly
    opted-in provisional ``"fast"`` profile, whose committed measured
    validation envelope records legitimate cases above its pre-registered
    ceilings with no BESTEST, A3, EnergyPlus-parity, or performance claim, or
    the readback-only ``"experimental_script_f"`` label for the experimental
    ScriptF construction, which cannot be persisted. ``interior_longwave``,
    ``interior_convection`` and ``window_interior_convection`` name the
    models the built solver actually runs; a zero-eligible category reports
    its effective fallback model (``"star_mesh_linearized_293k"``,
    ``"ashrae_simple_frozen"``, ``"static_u_factor_film"``).
    """

    profile: Literal["accurate", "fast", "experimental_script_f"]
    interior_longwave: Literal[
        "star_mesh_exact_t4",
        "star_mesh_linearized_293k",
        "script_f_experimental",
    ]
    interior_convection: Literal["tarp_per_step", "ashrae_simple_frozen"]
    window_interior_convection: Literal["iso_15099", "static_u_factor_film"]


class ResolvedZoneDict(TypedDict):
    """One resolved thermal zone in the ``Dwelling.resolved_model()`` and
    ``DwellingBlueprint.validate()`` read-backs.

    Read from the read-back's ``"zones"`` list, sorted by ascending ``id``.
    ``name`` is the canonical display name (``"Indoor"`` for the lowest-id
    zone, ``"Zone<id>"`` otherwise) and ``zone_type`` the canonical
    zone-type label, which keeps a custom zone's raw HPXML location string.
    ``is_conditioned`` is true for space classified as conditioned.
    ``volume_m3`` is the assembled zone air volume and ``floor_area_m2`` the
    resolved floor area, ``None`` when geometry resolution neither declares
    nor derives one.
    """

    id: int
    name: str
    zone_type: str
    is_conditioned: bool
    volume_m3: float
    floor_area_m2: float | None


class TelemetryZoneDict(TypedDict):
    """The per-zone vectors ``Telemetry.zone()`` returns.

    Every list is aligned index-for-index in ascending zone-id order:
    ``names`` are the canonical display names, ``ids`` the 1-based zone ids,
    ``zone_types`` the canonical zone-type labels, ``is_conditioned`` the
    conditioned-space flags, and ``temperature_c``, ``setpoint_heat_c``,
    ``setpoint_cool_c`` and ``energy_balance_residuals`` the per-zone values.
    ``outdoor_temp_c`` and ``outdoor_humidity_ratio`` are scalars.
    """

    names: list[str]
    ids: list[int]
    zone_types: list[str]
    is_conditioned: list[bool]
    temperature_c: list[float]
    setpoint_heat_c: list[float]
    setpoint_cool_c: list[float]
    outdoor_temp_c: float
    outdoor_humidity_ratio: float
    energy_balance_residuals: list[float]


class TelemetryEquipmentDict(TypedDict):
    """The per-equipment vectors ``Telemetry.equipment()`` returns.

    Every list is aligned index-for-index with ``names``: ``modes``,
    ``soc``, ``power_w`` and ``der1547_tripped`` are the per-equipment
    diagnostics, and ``remote_dr_addressable`` is ``1.0`` for an explicitly
    addressable HVAC controller, ``0.0`` for an explicitly not-addressable
    one, and ``NaN`` for unspecified HVAC and all non-HVAC equipment.
    """

    names: list[str]
    modes: list[float]
    soc: list[float]
    power_w: list[float]
    der1547_tripped: list[float]
    remote_dr_addressable: list[float]


class DailyProfileSchedule(TypedDict):
    """A weekday/weekend hourly profile scaled by monthly multipliers.

    ``weekday`` and ``weekend`` carry 24 finite values each; an absent
    ``month_multipliers`` defaults to twelve ones and an absent ``max_value``
    to one. The natural-ventilation resolver requires every knowable product
    to lie in ``[0, 1]``.
    """

    kind: Literal["daily_profile"]
    weekday: list[float]
    weekend: list[float]
    month_multipliers: NotRequired[list[float]]
    max_value: NotRequired[float]


class ColumnRefSchedule(TypedDict):
    """A schedule read from a custom-domain column at ``col_idx``.

    ``boundary`` selects the out-of-range index behaviour and defaults to
    ``"Clamp"``.
    """

    kind: Literal["column_ref"]
    col_idx: int
    boundary: NotRequired[Literal["Clamp", "Wrap", "Error"]]


class SolarAwareSchedule(TypedDict):
    """A three-phase day model driven by solar altitude.

    ``daytime_fraction``, ``evening_fraction`` and ``overnight_fraction``
    apply above the dusk threshold, between the thresholds, and below the
    dawn threshold. ``month_multipliers`` and ``max_value`` default as for a
    daily profile.
    """

    kind: Literal["solar_aware"]
    daytime_fraction: float
    evening_fraction: float
    overnight_fraction: float
    dusk_altitude_threshold_deg: float
    dawn_altitude_threshold_deg: float
    month_multipliers: NotRequired[list[float]]
    max_value: NotRequired[float]


class DayOfWeekFilter(TypedDict):
    """A specific day of the week, the tagged ``Day`` filter form."""

    Day: Literal["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]


class TimeWindowDict(TypedDict):
    """One time-of-day window in a ``time_windows`` schedule.

    ``day`` is ``"Any"``, ``"Weekdays"``, ``"Weekends"`` or a tagged
    ``Day`` filter; times are minutes from midnight with a half-open
    ``[start_minute, end_minute)`` range and ``end_minute`` up to 1440.
    ``noise``, ``min_value`` and ``max_value`` are the serialized window's
    fields: operable windows refuse a noisy window, so ``noise`` is ``None``
    on every accepted window.
    """

    day: Literal["Any", "Weekdays", "Weekends"] | DayOfWeekFilter
    start_minute: int
    end_minute: int
    value: float
    noise: NotRequired[None]
    min_value: NotRequired[float | None]
    max_value: NotRequired[float | None]


class TimeWindowsSchedule(TypedDict):
    """A window-based schedule evaluated in declaration order.

    The first matching window wins; ``default`` applies when none matches
    and may be absent. ``seed`` is the serialized window set's optional
    keystream seed, ``None`` for a deterministic schedule; a noisy window is
    refused for operable windows.
    """

    kind: Literal["time_windows"]
    windows: list[TimeWindowDict]
    default: NotRequired[float | None]
    seed: NotRequired[list[int] | None]


NaturalVentilationSchedule = (
    DailyProfileSchedule
    | ColumnRefSchedule
    | SolarAwareSchedule
    | TimeWindowsSchedule
)

class ArrowStreamExportable(Protocol):
    """Any object exporting its data as an Arrow stream.

    The Arrow PyCapsule interface: the engine's result tables (a report's
    ``arrow()`` export, a fleet table's) implement it, and every Arrow
    consumer (polars, pyarrow, pandas through pyarrow) imports the stream
    with the underlying buffers shared, zero-copy.
    """

    def __arrow_c_stream__(
        self, requested_schema: object | None = None
    ) -> object:
        """The object's data as a capsule holding an Arrow C stream."""
        ...


class ArrowArrayExportable(Protocol):
    """Any object exporting its data as a single Arrow record batch.

    The Arrow PyCapsule array interface: the engine's batch callback
    delivers each report batch as one (the ``Dwelling.attach_callback``
    callable's second argument), and every Arrow consumer (polars,
    pyarrow, pandas through pyarrow) imports it with the underlying
    buffers shared, zero-copy.
    """

    def __arrow_c_array__(
        self, requested_schema: object | None = None
    ) -> tuple[object, object]:
        """The object's schema and data as capsules holding the Arrow C
        array interface."""
        ...


# ---------------------------------------------------------------------------
# HVAC performance curves and stage tables
# ---------------------------------------------------------------------------

HvacRatingKindName = Literal[
    "SEER",
    "SEER2",
    "EER",
    "EER2",
    "CEER",
    "KW_PER_TON",
    "HSPF",
    "HSPF2",
    "AFUE",
    "PERCENT",
    "COP",
    "CSPF",
]

SpeedControlModeName = Literal[
    "single_speed",
    "two_speed_setpoint",
    "two_speed_time",
    "two_speed_alternating",
    "multi_speed_interpolated",
    "variable_speed",
]


class HvacRating(TypedDict):
    """A declared efficiency rating: its metric and value.

    ``kind`` is the canonical uppercase metric name; ``value`` is in the
    metric's own unit (SEER/EER dimensionless, ``KW_PER_TON`` in kW/ton).
    """

    kind: HvacRatingKindName
    value: float


class HvacCurveRatingPoint(TypedDict):
    """The rated operating anchor a curve set is validated against.

    ``x1_c`` is the indoor entering-air temperature (cooling wet-bulb or
    heating dry-bulb) and ``x2_c`` the outdoor/source temperature, both in
    Celsius.
    """

    x1_c: float
    x2_c: float


class HvacCurveBounds(TypedDict):
    """Declared temperature and dimensionless bounds for a curve set.

    Each axis is paired: supply both endpoints or neither.
    """

    x1_min_c: NotRequired[float]
    x1_max_c: NotRequired[float]
    x2_min_c: NotRequired[float]
    x2_max_c: NotRequired[float]
    ff_min: NotRequired[float]
    ff_max: NotRequired[float]
    plf_min: NotRequired[float]
    plf_max: NotRequired[float]


class HvacStageCurveBounds(TypedDict):
    """Per-stage flow-fraction and part-load bounds, each axis paired."""

    ff_min: NotRequired[float]
    ff_max: NotRequired[float]
    plf_min: NotRequired[float]
    plf_max: NotRequired[float]


class HvacStageCurves(TypedDict):
    """One stage's performance curves.

    ``capacity_ft``/``eir_ft`` are the six-coefficient temperature
    polynomials and ``capacity_ff``/``eir_ff``/``plf_fplr`` the
    three-coefficient flow/part-load quadratics.
    """

    capacity_ft: NotRequired[list[float]]
    eir_ft: NotRequired[list[float]]
    capacity_ff: NotRequired[list[float]]
    eir_ff: NotRequired[list[float]]
    plf_fplr: NotRequired[list[float]]
    bounds: NotRequired[HvacStageCurveBounds]


class HvacCurveSet(TypedDict):
    """The typed performance-curve set a DX constructor accepts.

    ``stages`` is required and non-empty; one entry broadcasts across every
    effective stage. ``bounds`` and ``rated_point`` are optional.
    """

    stages: list[HvacStageCurves]
    bounds: NotRequired[HvacCurveBounds]
    rated_point: NotRequired[HvacCurveRatingPoint]


class HvacStageTable(TypedDict):
    """The composition-resolved stage table of one DX equipment unit.

    Read from ``DwellingBlueprint.hvac_stage_table`` and
    ``DwellingBlueprintRef.hvac_stage_table`` (before the build), and from
    ``Dwelling.hvac_stage_table`` (after autosizing and dwelling-level
    overrides). ``stage_capacities_w`` is ``None`` on the pre-build surface
    while the capacity is deferred to autosizing; ``stage_capacity_ratios`` is
    populated even then. The optional keys are omitted when the unit does not
    carry them.
    """

    stage_capacities_w: list[float] | None
    stage_capacity_ratios: NotRequired[list[float]]
    stage_eirs: list[float]
    stage_shrs: NotRequired[list[float]]
    curves: NotRequired[HvacCurveSet]
    speed_control_mode: NotRequired[SpeedControlModeName]
    plf_cd: NotRequired[float]
    rating: NotRequired[HvacRating]
    autosize: bool


# ---------------------------------------------------------------------------
# Multi-head mini-split configuration and stage summary
# ---------------------------------------------------------------------------

MshpModePriorityName = Literal["load_priority", "zone_count_priority", "master_zone"]
MshpCapacityAllocationName = Literal["water_filling", "pro_rata", "priority_order"]
MshpDefrostControlName = Literal["on_demand", "timed", "disabled"]
MshpDefrostStrategyName = Literal["reverse_cycle", "resistive"]
MshpSpeedControlModeName = Literal["multi_speed_interpolated", "variable_speed"]
MshpOutdoorModelName = Literal["vrf_sys_curve", "multispeed_stages"]


class MshpVrfSysCurveAxis(TypedDict):
    """One explicit EnergyPlus VRF system-curve outdoor axis.

    ``rated_capacity_w`` and ``rated_eir`` are required; the curve arrays and
    part-load parameters default to the typed composite model's values.
    """

    rated_capacity_w: float
    rated_eir: float
    cap_ft: NotRequired[list[float]]
    eir_ft: NotRequired[list[float]]
    outdoor_temp_boundary_c: NotRequired[float | None]
    cap_ft_high: NotRequired[list[float] | None]
    eir_ft_high: NotRequired[list[float] | None]
    eir_fplr_low: NotRequired[list[float]]
    eir_fplr_high: NotRequired[list[float] | None]
    plf_fplr: NotRequired[list[float]]
    min_plr: NotRequired[float]


class MshpMultispeedAxis(TypedDict):
    """One resolved multi-speed outdoor stage axis.

    ``stage_capacities_w`` and ``stage_eirs`` are required and length-matched;
    a v1 multi-head axis needs at least three non-decreasing stages. Cooling
    SHR is governed per indoor head (``rated_shr``); outdoor ``curves`` accept
    temperature (``capacity_ft``, ``eir_ft``) and part-load (``plf_fplr``)
    curves only (no flow-fraction curves or bounds).
    """

    stage_capacities_w: list[float]
    stage_eirs: list[float]
    speed_control_mode: NotRequired[MshpSpeedControlModeName]
    plf_cd: NotRequired[float]
    min_plr: NotRequired[float | None]
    curves: NotRequired[HvacCurveSet | None]


class MshpOutdoorAxis(TypedDict):
    """One multi-head outdoor performance axis declaration.

    Exactly one of ``rating``, ``vrf_sys_curve``, or ``multispeed_stages`` is
    required. ``rated_capacity_w`` accompanies ``rating``: omitted leaves the
    axis autosized, supplied fixes the outdoor capacity.
    """

    rating: NotRequired[HvacRating]
    rated_capacity_w: NotRequired[float | None]
    vrf_sys_curve: NotRequired[MshpVrfSysCurveAxis]
    multispeed_stages: NotRequired[MshpMultispeedAxis]


class MshpCombinationRatioCurve(TypedDict):
    """One cubic combination-ratio capacity-correction curve."""

    coeffs: list[float]
    input_min: NotRequired[float]
    input_max: NotRequired[float]
    output_min: NotRequired[float | None]
    output_max: NotRequired[float | None]


class MshpVrfCurveSummary(TypedDict):
    """Resolved VRF curve coefficients reported by a multi-head stage table."""

    cap_ft: list[float]
    eir_ft: list[float]
    cap_ft_high: list[float] | None
    eir_ft_high: list[float] | None
    outdoor_temp_boundary_c: float | None
    eir_fplr_low: list[float]
    eir_fplr_high: list[float] | None
    plf_fplr: list[float]
    min_plr: float


class MshpOutdoorAxisSummary(TypedDict):
    """One outdoor axis of the ``MshpStageTable`` summary.

    While the axis is deferred to autosizing (pre-build inspection),
    ``rated_capacity_w`` is ``0.0``, ``rated_eir`` is ``None``, and
    ``stage_capacities_w`` is empty while ``capacity_ratios`` carries the
    resolved ratio ladder; ``autosize`` is then ``True``.
    """

    model: MshpOutdoorModelName
    rated_capacity_w: float
    rated_eir: float | None
    stage_capacities_w: list[float]
    capacity_ratios: list[float]
    stage_eirs: list[float]
    speed_control_mode: MshpSpeedControlModeName | None
    curve_summary: MshpVrfCurveSummary | None
    autosize: bool


class MshpHeadSummary(TypedDict):
    """One ordered indoor-head entry of the ``MshpStageTable`` summary.

    While a head's capacity is deferred to autosizing (pre-build inspection),
    ``heating_capacity_w`` and ``cooling_capacity_w`` are ``0.0`` placeholders
    rather than real ratings; the axis ``autosize`` flag names the deferral.
    """

    head_id: str
    zone_key: str
    heating_capacity_w: float
    cooling_capacity_w: float
    rated_shr: float
    fan_power_w: float
    priority: int | None


class MshpStageTable(TypedDict):
    """The resolved multi-head stage/curve summary.

    Read from ``DwellingBlueprint.multi_head_stage_table``,
    ``DwellingBlueprintRef.multi_head_stage_table``, and
    ``Dwelling.multi_head_stage_table``. An outdoor capacity pending autosizing
    reports empty ``stage_capacities_w`` before the build and final capacities
    after autosizing. Head-only autosizing retains explicit outdoor stages.
    """

    cooling: MshpOutdoorAxisSummary
    heating: MshpOutdoorAxisSummary
    heads: list[MshpHeadSummary]


# ---------------------------------------------------------------------------
# DER grid-code configuration
# ---------------------------------------------------------------------------

GridCodeName = Literal[
    "ieee_1547_cat_i",
    "ieee_1547_cat_ii",
    "ieee_1547_cat_iii",
    "en_50549_1",
    "as_nzs_4777_2_2020_a2_region_a",
    "iec_61727",
    "custom",
]

Der1547CategoryName = Literal["I", "II", "III"]

DroopPowerReferenceName = Literal["rated_power", "frozen_power"]


class Der1547Overrides(TypedDict):
    """Operator overrides on a DER grid-code profile.

    Every field names the standard parameter it overrides. A named profile
    pins its nominal frequency and does not accept ``nominal_freq_hz``; a
    profile whose response is fixed by the standard (AS/NZS 4777.2) or
    disabled (IEC 61727) rejects the frequency-Watt parameters. An
    out-of-range or non-finite value is a configuration error naming the
    parameter.
    """

    uv1_v: NotRequired[float]
    uv1_s: NotRequired[float]
    uv2_v: NotRequired[float]
    uv2_s: NotRequired[float]
    ov1_v: NotRequired[float]
    ov1_s: NotRequired[float]
    ov2_v: NotRequired[float]
    ov2_s: NotRequired[float]
    nominal_freq_hz: NotRequired[float]
    uf1_hz: NotRequired[float]
    uf1_s: NotRequired[float]
    uf2_hz: NotRequired[float]
    uf2_s: NotRequired[float]
    of1_hz: NotRequired[float]
    of1_s: NotRequired[float]
    of2_hz: NotRequired[float]
    of2_s: NotRequired[float]
    fw_db_of_hz: NotRequired[float]
    fw_db_uf_hz: NotRequired[float]
    fw_k_of: NotRequired[float]
    fw_k_uf: NotRequired[float]
    es_v_low_pu: NotRequired[float]
    es_v_high_pu: NotRequired[float]
    es_f_low_hz: NotRequired[float]
    es_f_high_hz: NotRequired[float]
    es_delay_s: NotRequired[float]
    fw_of_ref: NotRequired[DroopPowerReferenceName]


class VoltVarSettings(TypedDict):
    """An IEEE 1547-2018 Volt-VAR curve and its response policy.

    Omitted coordinates take the Category B defaults on an IEEE profile and
    are required on a ``custom`` profile. Reactive coordinates are per unit
    of the inverter's apparent-power rating in injection-positive space.
    """

    v1_pu: NotRequired[float]
    v2_pu: NotRequired[float]
    v3_pu: NotRequired[float]
    v4_pu: NotRequired[float]
    q1_pu: NotRequired[float]
    q2_pu: NotRequired[float]
    q3_pu: NotRequired[float]
    q4_pu: NotRequired[float]
    open_loop_response_time_s: NotRequired[float]
    q_at_night: NotRequired[bool]


class VoltWattSettings(TypedDict):
    """An IEEE 1547-2018 Volt-Watt active-power ceiling.

    Omitted coordinates take the Category B defaults on an IEEE profile and
    are required on a ``custom`` profile. Non-negative active-power
    coordinates are per unit of the active-power rating in injection-positive
    space; a negative ``p2_pu`` is a storage charging request per unit of the
    charge rating.
    """

    v1_pu: NotRequired[float]
    v2_pu: NotRequired[float]
    p1_pu: NotRequired[float]
    p2_pu: NotRequired[float]
    open_loop_response_time_s: NotRequired[float]


class Der1547Settings(TypedDict):
    """A DER's grid-code response configuration.

    Exactly one of ``category`` (the legacy IEEE 1547-2018
    abnormal-performance category) or ``grid_code`` (a named profile, or
    ``custom`` for a fully declared profile) must be set. ``overrides``
    tunes the resolved profile; a named profile rejects
    ``overrides.nominal_freq_hz``. IEEE and custom profiles also accept the
    autonomous voltage curves and an optional inverter-priority override.
    """

    category: NotRequired[Der1547CategoryName]
    grid_code: NotRequired[GridCodeName]
    overrides: NotRequired[Der1547Overrides]
    volt_var: NotRequired[VoltVarSettings]
    volt_watt: NotRequired[VoltWattSettings]
    priority: NotRequired[Literal["Watt", "Var", "Cpf"]]


class VoltVarCurveDict(TypedDict):
    """A resolved IEEE 1547-2018 Volt-VAR curve.

    Read from a ``ResolvedEquipment`` entry's ``der_1547["volt_var"]`` when a
    Volt-VAR response is configured, or ``None`` when it is absent. Reactive
    coordinates are per unit of the inverter's apparent-power rating in
    injection-positive space.
    """

    v1_pu: float
    v2_pu: float
    v3_pu: float
    v4_pu: float
    q1_pu: float
    q2_pu: float
    q3_pu: float
    q4_pu: float
    open_loop_response_time_s: float
    q_at_night: bool


class VoltWattCurveDict(TypedDict):
    """A resolved IEEE 1547-2018 Volt-Watt active-power ceiling.

    Read from a ``ResolvedEquipment`` entry's ``der_1547["volt_watt"]`` when
    a Volt-Watt response is configured, or ``None`` when it is absent.
    Non-negative active-power coordinates are per unit of the active-power
    rating in injection-positive space; a negative ``p2_pu`` is per unit of
    the storage inverter's charge rating.
    """

    v1_pu: float
    v2_pu: float
    p1_pu: float
    p2_pu: float
    open_loop_response_time_s: float


class ResolvedDer1547Dict(TypedDict):
    """The live grid-code read-back of a configured DER.

    Read from a ``ResolvedEquipment`` entry's ``der_1547`` key, or ``None``
    when the equipment has no configured grid-code layer. ``grid_code`` is
    the resolved grid-code identifier (for example ``"ieee_1547_cat_ii"``
    even when configured via ``category="II"``), ``technology`` is the DER
    class the profile governs (``"non_synchronous"`` or ``"energy_storage"``),
    and ``inverter_priority`` is the live priority (``"Watt"``, ``"Var"`` or
    ``"Cpf"``) after any profile, runtime pin, or live update.
    """

    grid_code: GridCodeName
    technology: Literal["non_synchronous", "energy_storage"]
    inverter_priority: Literal["Watt", "Var", "Cpf"]
    volt_var: VoltVarCurveDict | None
    volt_watt: VoltWattCurveDict | None


class ResolvedParameterDict(TypedDict):
    """One typed resolved parameter read from a ``ResolvedEquipment`` entry."""

    name: str
    value: float
    unit: str


class ResolvedHvacControllerDict(TypedDict):
    """The live HVAC controller read-back of a thermostat-owning unit.

    Read from ``Dwelling.hvac_controller(name)``, a ``ResolvedEquipmentDict``
    entry's ``hvac_controller`` key, and ``DwellingBlueprint.validate()``.
    ``smart_thermostat`` is ``True`` for a smart thermostat, ``False`` for a
    conventional thermostat and ``None`` when unspecified;
    ``line_voltage_controller`` is ``True`` for a line-voltage controller,
    ``False`` for low voltage and ``None`` when unspecified;
    ``remote_dr_addressable`` is ``True`` when addressable, ``False`` when
    not addressable (explicitly or via a conventional thermostat), and ``None``
    when unspecified; and
    ``deadband_precision_c`` is the configured switching band in degrees
    Celsius, not the active event band.
    """

    smart_thermostat: bool | None
    line_voltage_controller: bool | None
    deadband_precision_c: float
    remote_dr_addressable: bool | None


DuctDistributionModeName = Literal["static", "dynamic", "legacy"]


class DuctDistributionDict(TypedDict):
    """The full resolved duct distribution read-back of an HVAC unit.

    Read from ``Dwelling.duct_distribution(name)``. ``mode`` is
    ``"static"``, ``"dynamic"``, or ``"legacy"``; ``effective_duct_dse`` is
    the distribution system efficiency the unit applies; ``served_fraction``
    and ``duct_loss_fraction`` are the static split's direct fractions;
    ``supply_leakage_frac``, ``return_leakage_frac``, ``supply_r_m2_k_w``,
    ``return_r_m2_k_w``, ``supply_ua_w_k``, and ``return_ua_w_k`` are the live
    duct configuration values; and ``fallback_served_fraction`` is the
    dynamic model's ASHRAE 152 fallback served fraction when it resolved, or
    ``None`` when the fallback is unrepresentable or the unit is not
    dynamic.
    """

    mode: DuctDistributionModeName
    effective_duct_dse: float
    served_fraction: float
    duct_loss_fraction: float
    supply_leakage_frac: float
    return_leakage_frac: float
    supply_r_m2_k_w: float
    return_r_m2_k_w: float
    supply_ua_w_k: float
    return_ua_w_k: float
    fallback_served_fraction: float | None


class ResolvedEquipmentDict(TypedDict):
    """One equipment entry in the resolved-model read-back.

    Read from ``Dwelling.resolved_model()["equipment"]`` and
    ``DwellingBlueprint.validate()["equipment"]``. The entry carries the
    equipment's identity, typed parameters and active setpoint labels beside
    its live metadata: ``inverter_capacity_va`` is the live inverter or EVSE
    apparent-power rating in VA for PV, Battery, and EV (including
    unidirectional EVs, which always report their live ``charger_capacity_va``;
    not a DER export-capability sentinel) and ``None`` for all other equipment,
    ``der_1547`` is the resolved grid-code read-back (``None`` when no layer is
    configured, including on a unidirectional EV), and ``hvac_controller`` is
    the live controller read-back (``None`` for equipment that is not a
    thermostat-owning HVAC unit).
    """

    name: str
    id: int
    end_use: str
    parameters: list[ResolvedParameterDict]
    heating_setpoint: str | None
    cooling_setpoint: str | None
    inverter_capacity_va: float | None
    der_1547: ResolvedDer1547Dict | None
    hvac_controller: ResolvedHvacControllerDict | None


# ---------------------------------------------------------------------------
# Residential electrical service
# ---------------------------------------------------------------------------

ElectricalServiceName = Literal[
    "north_america_split_phase",
    "north_america_three_phase_208v",
    "iec_single_phase_230v",
    "iec_three_phase_400v",
]

ServicePhaseName = Literal["split_phase", "single_phase", "three_phase_wye"]

ElectricalStandardName = Literal["nec", "iec"]

BusbarRuleName = Literal[
    "nec120_percent_opposite_ends",
    "service_rated",
    "iec_load_side_summation",
]

AmpacityStandardName = Literal["nec_residential", "iec60898_1"]


class ElectricalService(TypedDict):
    """An explicit electrical service table.

    ``line_to_neutral_v`` and ``standard`` are required; ``phase`` defaults
    to ``"split_phase"`` and ``busbar_rule`` to ``"service_rated"``.
    ``line_to_line_v`` is absent for a two-wire single-phase service and
    present otherwise. Unknown keys are rejected. A named preset string
    (``ElectricalServiceName``) may be passed in place of this table.
    """

    line_to_neutral_v: float
    standard: ElectricalStandardName
    phase: NotRequired[ServicePhaseName]
    line_to_line_v: NotRequired[float]
    busbar_rule: NotRequired[BusbarRuleName]
    main_breaker_a: NotRequired[int]
    busbar_rating_a: NotRequired[int]


class ResolvedElectricalServiceDict(TypedDict):
    """The dwelling's live electrical service as both read-backs return it.

    Read from ``Dwelling.resolved_model()["electrical_service"]`` and
    ``DwellingBlueprint.validate()["electrical_service"]``, refreshed by
    ``Dwelling.upgrade_panel`` and ``Dwelling.set_electrical_service``, and
    passed to a custom equipment's ``validate_electrical_service`` hook. Every
    key is always present: ``line_to_line_v`` is ``None`` for a two-wire
    single-phase service, ``main_breaker_a`` and ``busbar_rating_a`` are
    ``None`` when undeclared, and the preset shape is never collapsed to a
    bare string. ``phase``, ``standard`` and ``busbar_rule`` use the same
    snake_case spellings as ``ElectricalService``.
    """

    phase: ServicePhaseName
    line_to_neutral_v: float
    line_to_line_v: float | None
    standard: ElectricalStandardName
    busbar_rule: BusbarRuleName
    main_breaker_a: int | None
    busbar_rating_a: int | None


class BranchCircuit(TypedDict):
    """A resistance water heater's dedicated branch circuit.

    ``breaker_a`` is required; ``voltage_v`` defaults to the resolved
    service's phase voltage, ``phase_count`` to 3 on a three-phase wye
    service and 1 otherwise, and ``continuous_derate`` to 0.80 on an NEC
    service and 1.0 on an IEC service. Unknown keys are rejected.
    """

    breaker_a: int
    voltage_v: NotRequired[float]
    phase_count: NotRequired[Literal[1, 3]]
    continuous_derate: NotRequired[float]


class ZipOverride(TypedDict):
    """A partial override of one equipment class's ZIP coefficients.

    Every field is optional: a present field replaces the class's effective
    value (including any earlier replacement), an absent one keeps it. The
    merged row must still satisfy the ZIP invariants (``zp + ip + pp`` ≈ 1.0
    and, when ``pf`` is nonzero,
    ``zq + iq + pq`` ≈ 1.0), or the override is rejected. Unknown keys are
    rejected.
    """

    zp: NotRequired[float]
    ip: NotRequired[float]
    pp: NotRequired[float]
    zq: NotRequired[float]
    iq: NotRequired[float]
    pq: NotRequired[float]
    pf: NotRequired[float]
    v0: NotRequired[float]


class SecondaryMotorPf(TypedDict):
    """A secondary motor power-factor override.

    ``fan`` retargets an indoor blower or condenser fan motor; ``pump``
    retargets a hydronic or ground-loop circulation pump motor. Both are
    optional; every present value must be finite and in ``(0.0, 1.0]``
    (``1.0`` yields zero reactive power). Unknown keys are rejected, and a
    component the equipment does not have is refused at construction.
    """

    fan: NotRequired[float]
    pump: NotRequired[float]
