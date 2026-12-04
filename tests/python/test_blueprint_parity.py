"""Verify DwellingBlueprint.from_hpxml().build() == Dwelling.from_hpxml()."""

from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER

from hares import Dwelling, DwellingBlueprint, SimulationConfig


def test_blueprint_parity_default():
    dw1 = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            start_time="2019-01-01T00:00:00",
        ),
    )
    dw1.initialize()

    bp = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            start_time="2019-01-01T00:00:00",
        ),
    )
    dw2 = bp.build()
    dw2.initialize()

    assert sorted(dw1.equipment_names()) == sorted(dw2.equipment_names())

    for _ in range(5):
        r1 = dw1.step()
        r2 = dw2.step()
        assert r1 is not None
        assert r2 is not None
        assert abs(r1["net_electric_power_w"] - r2["net_electric_power_w"]) < 1e-6


def test_blueprint_equipment_names():
    bp = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            start_time="2019-01-01T00:00:00",
        ),
    )
    names = bp.equipment_names()
    assert isinstance(names, list)
    assert all(isinstance(n, str) for n in names)
    assert len(names) >= 3


def test_blueprint_build_deterministic():
    """Same blueprint built twice produces identical results."""
    bp1 = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            master_seed=42,
            start_time="2019-01-01T00:00:00",
        ),
    )
    dw1 = bp1.build()
    dw1.initialize()

    bp2 = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            master_seed=42,
            start_time="2019-01-01T00:00:00",
        ),
    )
    dw2 = bp2.build()
    dw2.initialize()

    for _ in range(5):
        r1 = dw1.step()
        r2 = dw2.step()
        assert r1 is not None and r2 is not None
        for key in r1:
            if key in r2 and isinstance(r1[key], float) and "Temperature" not in key:
                assert abs(r1[key] - r2[key]) < 1e-5, \
                    f"Mismatch in {key}: {r1[key]} vs {r2[key]}"
