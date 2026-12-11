"""The grid-signal input channel: frequency and price (schedule row 13).

The frequency is a first-class grid input: ``set_frequency`` sits beside
``set_grid_voltage`` on the Python surface, the declared service frequency
is the fallback when no override was given, and a voltage call never
overwrites a set frequency. The price channel reaches a fleet federate's dwellings
exactly as the single dwelling federate applies it (one boundary
behavior; see docs/cosim.md).
"""

from __future__ import annotations

from pathlib import Path

import pyarrow as pa
import pytest
from conftest import make_dwelling

from hares import (
    PV,
    Der1547Settings,
    Destination,
    DwellingConfig,
    GridServiceConfig,
    ReportSpec,
    Selection,
    SimulationConfig,
    SteppableFleet,
)

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"

# A 50 Hz grid-code profile: the non-60 Hz nominal with every frequency
# override it requires, around the IEC 60038 50 Hz service.
FIFTY_HZ_DER: Der1547Settings = {
    "category": "II",
    "overrides": {
        "nominal_freq_hz": 50.0,
        "uf2_hz": 46.5,
        "uf1_hz": 48.5,
        "of1_hz": 51.2,
        "of2_hz": 52.0,
        "es_f_low_hz": 49.5,
        "es_f_high_hz": 50.1,
    },
}


def _fleet_config(bldg_id: int = 1) -> DwellingConfig:
    sim_config = SimulationConfig(start_time="2019-01-01T00:00:00", duration=3600, time_res=60)
    return DwellingConfig(
        hpxml=str(EXAMPLES / "BEopt_example.xml"),
        schedule=str(EXAMPLES / "BEopt_example_schedule.csv"),
        weather=str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        config=sim_config,
        bldg_id=bldg_id,
    )


def _grid_config(
    frequency_hz: float, *, reports: list[ReportSpec] | None = None
) -> SimulationConfig:
    """A noon run on a service whose declared nominal frequency is
    ``frequency_hz``, with the given reports."""
    return SimulationConfig(
        start_time="2019-01-01T12:00:00",
        duration=3600,
        time_res=900,
        grid=GridServiceConfig(frequency_hz=frequency_hz),
        reports=reports,
    )


class TestFrequencyChannel:
    def test_frequency_passes_through_and_survives_a_voltage_call(self):
        """The pass-through witness: set 59.8 Hz, read the simulation's
        frequency. The RED state at the parent was the 60 Hz constant:
        ``set_frequency`` did not exist on the surface, and
        ``set_grid_voltage`` overwrote ``frequency_hz`` with the constant
        on every call."""
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.set_frequency(59.8)
        dw.set_grid_voltage(0.7)
        dw.step()
        env = dw.latest_env()
        assert env["grid_frequency_hz"] == pytest.approx(59.8), (
            "the set frequency must survive the later voltage call"
        )
        assert env["grid_voltage_pu"] == pytest.approx(0.7)

    def test_frequency_only_override_keeps_the_default_voltage(self):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.set_frequency(59.3)
        dw.step()
        env = dw.latest_env()
        assert env["grid_frequency_hz"] == pytest.approx(59.3)
        assert env["grid_voltage_pu"] == pytest.approx(1.0), (
            "a frequency-only override composes with the default utility "
            "voltage, not a substitute for it"
        )

    def test_without_an_override_the_default_60hz_service_falls_back(self):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.step()
        env = dw.latest_env()
        assert env["grid_frequency_hz"] == pytest.approx(60.0)
        assert env["nominal_frequency_hz"] == pytest.approx(60.0)

    def test_telemetry_publishes_both_frequencies_under_a_disturbance(self):
        """The telemetry's instantaneous channel tracks the disturbance
        while the nominal channel stays the declared 60 Hz service."""
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.set_frequency(59.8)
        dw.step()
        telemetry = dw.telemetry()
        assert telemetry.grid_frequency_hz == pytest.approx(59.8)
        assert telemetry.nominal_frequency_hz == pytest.approx(60.0)
        env = dw.latest_env()
        assert env["grid_frequency_hz"] == pytest.approx(59.8)
        assert env["nominal_frequency_hz"] == pytest.approx(60.0)

    def test_out_of_band_frequencies_are_rejected(self):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        for invalid in (-59.8, 0.0, 39.9, 80.1, 600.0):
            with pytest.raises(Exception, match="grid frequency override"):
                dw.set_frequency(invalid)
        for non_finite in (float("nan"), float("inf"), float("-inf")):
            with pytest.raises(Exception, match="frequency_hz must be finite"):
                dw.set_frequency(non_finite)

    def test_fleet_frequency_override_applies_to_every_dwelling(self):
        fleet = SteppableFleet.from_configs(
            [_fleet_config(1), _fleet_config(2)], n_threads=0
        )
        fleet.set_frequency_all(59.8)
        fleet.set_frequency(1, 59.3)
        fleet.set_frequency(1, 59.8)
        with pytest.raises(Exception, match="grid frequency override"):
            fleet.set_frequency(0, 600.0)


class TestFiftyHzDwellingJourney:
    """The assembled 50 Hz journey: a declared 50 Hz service with a 50 Hz
    DER 1547 profile, stepped through nominal and a disturbance, reads the
    same values across telemetry, ``latest_env`` and a named report
    column."""

    def _fifty_hz_config(self) -> SimulationConfig:
        return _grid_config(
            50.0,
            reports=[
                ReportSpec(
                    "frame",
                    Selection.named(["Grid Frequency (Hz)"]),
                    Destination.memory(),
                )
            ],
        )

    def test_configured_fifty_hz_dwelling_rides_trips_and_reconnects(self):
        dw = make_dwelling(sim_config=self._fifty_hz_config())
        dw.add_pv(
            PV("TestPV", capacity_w=5000, tilt=30.0, azimuth=180.0, der_1547=FIFTY_HZ_DER)
        )

        def pv_tripped() -> float:
            equipment = dw.telemetry().equipment()
            return equipment["der1547_tripped"][equipment["names"].index("TestPV")]

        # Nominal 50.0 Hz: the 50 Hz profile rides its own nominal and the
        # declared service frequency is published on every surface.
        dw.step()
        telemetry = dw.telemetry()
        assert telemetry.grid_frequency_hz == pytest.approx(50.0)
        assert telemetry.nominal_frequency_hz == pytest.approx(50.0)
        env = dw.latest_env()
        assert env["grid_frequency_hz"] == pytest.approx(50.0)
        assert env["nominal_frequency_hz"] == pytest.approx(50.0)
        assert pv_tripped() == 0.0

        # An under-frequency disturbance below uf1's 48.5 Hz trips UF1 while
        # the nominal stays the declared 50 Hz service.
        dw.set_frequency(47.0)
        dw.step()
        telemetry = dw.telemetry()
        assert telemetry.grid_frequency_hz == pytest.approx(47.0)
        assert telemetry.nominal_frequency_hz == pytest.approx(50.0), (
            "a runtime disturbance never overwrites the declared nominal"
        )
        env = dw.latest_env()
        assert env["grid_frequency_hz"] == pytest.approx(47.0)
        assert env["nominal_frequency_hz"] == pytest.approx(50.0)
        assert pv_tripped() == 1.0, "47.0 Hz trips UF1 on the 50 Hz profile"

        # 900 s inside the 49.5..50.1 Hz enter-service window reconnects.
        dw.set_frequency(50.0)
        dw.step()
        assert pv_tripped() == 0.0

        # The named report column records the per-step frequencies, with
        # the declared hertz unit on the Arrow field.
        result = dw.finish()
        frame = result.reports[0].table()
        assert frame["Grid Frequency (Hz)"].to_list() == pytest.approx([50.0, 47.0, 50.0])
        reader = pa.RecordBatchReader.from_stream(result.reports[0].arrow())
        metadata = reader.read_all().schema.field("Grid Frequency (Hz)").metadata
        assert metadata is not None and metadata[b"unit"] == b"Hz"

    def test_a_mismatched_der_profile_fails_closed_at_attachment(self):
        """A 60 Hz DER profile cannot attach to the 50 Hz service: the
        mismatch is refused at equipment init, naming the service."""
        dw = make_dwelling(sim_config=self._fifty_hz_config())
        with pytest.raises(Exception, match="simulation.grid.frequency_hz"):
            dw.add_pv(
                PV(
                    "TestPV",
                    capacity_w=5000,
                    tilt=30.0,
                    azimuth=180.0,
                    der_1547={"category": "II"},
                )
            )

    @pytest.mark.parametrize(
        ("declared_hz", "disturbed_hz"),
        [(50.0, 49.2), (60.0, 59.3)],
        ids=["fifty_hz", "sixty_hz"],
    )
    def test_actor_environment_grid_dict_publishes_the_nominal_frequency(
        self, declared_hz: float, disturbed_hz: float
    ):
        """The actor environment dict's grid channel carries the declared
        nominal beside the instantaneous frequency, invariant under a
        runtime disturbance, on both standard services."""
        from hares import Actor

        seen: list[dict] = []

        class GridRecordingActor(Actor):
            def __init__(self) -> None:
                super().__init__()
                self.name = "GridRecordingActor"

            def decide(self, env):
                seen.append(env["grid"])
                return []

        dw = make_dwelling(sim_config=_grid_config(declared_hz))
        dw.add_actor(GridRecordingActor())
        dw.set_frequency(disturbed_hz)
        dw.step()
        assert seen, "the actor's decide ran on the step"
        assert seen[-1]["frequency_hz"] == pytest.approx(disturbed_hz)
        assert seen[-1]["nominal_frequency_hz"] == pytest.approx(declared_hz)


class TestFleetPriceChannel:
    def test_fleet_price_signal_all_applies_to_every_dwelling(self):
        """The fleet binding's price surface: the same signal every home,
        applied through each dwelling's own price signal, exactly the
        single dwelling's application."""
        fleet = SteppableFleet.from_configs([_fleet_config(1), _fleet_config(2)], n_threads=0)
        fleet.set_price_signal_all(0.42)
        entries = fleet.step()
        assert len(entries) == 2
        for entry in entries:
            assert entry["ok"] is True

    def test_fleet_price_signal_all_rejects_non_finite(self):
        fleet = SteppableFleet.from_configs([_fleet_config(1)], n_threads=0)
        with pytest.raises(ValueError):
            fleet.set_price_signal_all(float("nan"))

    def test_fleet_update_price_signal_all_rejects_an_unknown_key(self):
        """The fleet's dict form runs the dwelling dict setter's key
        contract: an unknown key is refused naming it, never silently
        dropped."""
        fleet = SteppableFleet.from_configs([_fleet_config(1)], n_threads=0)
        with pytest.raises(ValueError, match="ghg"):
            fleet.update_price_signal_all({"electricity_price": 0.2, "ghg": 0.4})
