"""Tests for ElectricTariff and GasTariff PyO3 bindings."""

from __future__ import annotations

import pytest
from conftest import make_dwelling

from hares import ElectricTariff, GasTariff, GasTariffBuilder, TariffBuilder


def _make_simple_tou_builder() -> TariffBuilder:
    """Build a basic 2-period TOU tariff builder (on-peak / off-peak)."""
    return (
        ElectricTariff.builder()
        .set_name("Simple TOU")
        .add_tou_period(
            "on-peak",
            [{"day": "weekdays", "start_hour": 16, "end_hour": 21}],
            "summer",
        )
        # The coverage base: every hour the on-peak window leaves
        # unmatched must still price, or the tariff fails validation.
        .add_tou_period(
            "off-peak",
            [{"day": "any", "start_minute": 0, "end_minute": 1440}],
            "all",
        )
        .add_energy_rate("on-peak", "summer", 0.35)
        .add_energy_rate("off-peak", "all", 0.10)
    )


class TestBuilderSimpleTou:
    def test_builds_successfully(self) -> None:
        tariff = _make_simple_tou_builder().build()
        assert tariff.name == "Simple TOU"

    def test_repr_contains_name(self) -> None:
        tariff = _make_simple_tou_builder().build()
        r = repr(tariff)
        assert "Simple TOU" in r
        assert "tou_periods=2" in r
        assert "energy_rates=2" in r

    def test_energy_rate_values(self) -> None:
        tariff = _make_simple_tou_builder().build()
        d = tariff.to_dict()
        rates = {r["period_name"]: r["rate_per_kwh"] for r in d["energy_rates"]}
        assert rates["on-peak"] == pytest.approx(0.35)
        assert rates["off-peak"] == pytest.approx(0.10)


class TestBuilderWithDemandCharges:
    def test_demand_rate_with_ratchet(self) -> None:
        tariff = (
            _make_simple_tou_builder()
            .add_demand_rate(
                18.50,
                "summer",
                period_name="on-peak",
                ratchet_fraction=0.85,
                lookback_months=11,
            )
            .build()
        )
        d = tariff.to_dict()
        assert len(d["demand_rates"]) == 1
        dr = d["demand_rates"][0]
        assert dr["rate_per_kw"] == pytest.approx(18.50)
        assert dr["ratchet"]["minimum_fraction"] == pytest.approx(0.85)
        assert dr["ratchet"]["lookback_months"] == 11

    def test_demand_rate_without_ratchet(self) -> None:
        tariff = (
            _make_simple_tou_builder()
            .add_demand_rate(10.0, "all")
            .build()
        )
        d = tariff.to_dict()
        assert len(d["demand_rates"]) == 1
        assert d["demand_rates"][0]["ratchet"] is None

    def test_partial_ratchet_args_raises(self) -> None:
        with pytest.raises(ValueError, match="ratchet_fraction and lookback_months"):
            _make_simple_tou_builder().add_demand_rate(
                10.0, "summer", ratchet_fraction=0.5
            )


class TestBuilderWithTiers:
    def test_tiered_rates(self) -> None:
        tariff = (
            ElectricTariff.builder()
            .set_name("Tiered")
            .set_tiered_rates("summer", [500.0, 1000.0], [0.10, 0.15, 0.25])
            .build()
        )
        d = tariff.to_dict()
        assert len(d["tiered_rates"]) == 1
        assert len(d["tiered_rates"][0]["thresholds_kwh"]) == 2

    def test_invalid_tier_count_raises(self) -> None:
        with pytest.raises(ValueError):
            ElectricTariff.builder().set_tiered_rates(
                "all", [500.0], [0.10, 0.15, 0.25]
            )


class TestBuilderChaining:
    def test_all_methods_return_builder(self) -> None:
        b = ElectricTariff.builder()
        assert isinstance(b, TariffBuilder)

        b = b.set_name("Chain Test")
        assert isinstance(b, TariffBuilder)

        b = b.add_tou_period(
            "peak",
            [{"day": "any", "start_hour": 16, "end_hour": 21}],
            "all",
        )
        assert isinstance(b, TariffBuilder)

        b = b.add_energy_rate("peak", "all", 0.30)
        assert isinstance(b, TariffBuilder)

        # The coverage base: every hour the peak window leaves unmatched
        # must still price, or the tariff fails validation.
        b = b.add_tou_period(
            "off-peak",
            [{"day": "any", "start_hour": 0, "end_hour": 24}],
            "all",
        )
        assert isinstance(b, TariffBuilder)

        b = b.add_energy_rate("off-peak", "all", 0.10)
        assert isinstance(b, TariffBuilder)

        b = b.add_demand_rate(10.0, "all")
        assert isinstance(b, TariffBuilder)

        b = b.set_tiered_rates("all", [500.0], [0.10, 0.20])
        assert isinstance(b, TariffBuilder)

        b = b.set_fixed_charges(monthly_usd=12.0)
        assert isinstance(b, TariffBuilder)

        b = b.set_export_net_metering()
        assert isinstance(b, TariffBuilder)

        b = b.set_export_flat_rate(0.08)
        assert isinstance(b, TariffBuilder)

        b = b.set_minimum_charge(5.0)
        assert isinstance(b, TariffBuilder)

        tariff = b.build()
        assert isinstance(tariff, ElectricTariff)

    def test_fluent_one_liner(self) -> None:
        tariff = (
            ElectricTariff.builder()
            .set_name("Fluent")
            .add_tou_period(
                "peak",
                [{"day": "any", "start_hour": 14, "end_hour": 20}],
                "all",
            )
            .add_energy_rate("peak", "all", 0.25)
            # The coverage base: every hour the peak window leaves
            # unmatched must still price, or the tariff fails validation.
            .add_tou_period(
                "off-peak",
                [{"day": "any", "start_hour": 0, "end_hour": 24}],
                "all",
            )
            .add_energy_rate("off-peak", "all", 0.10)
            .set_fixed_charges(monthly_usd=10.0)
            .build()
        )
        assert tariff.name == "Fluent"


class TestFromDictRoundtrip:
    def test_roundtrip(self) -> None:
        original = _make_simple_tou_builder().set_fixed_charges(monthly_usd=15.0).build()
        d = original.to_dict()
        restored = ElectricTariff.from_dict(d)
        assert original == restored

    def test_non_finite_value_fails_loudly(self) -> None:
        """A NaN/±inf float in a tariff dict must fail loudly — never
        silently become the field's default. The boundary converter
        (`py_to_json_value`, py_tariff.rs) routes non-finite floats through
        `serde_json::json!(f)`, which writes them as `null` (JSON cannot
        represent them); for an `Option<f64>` field like `minimum_charge`
        the null deserializes as `None`, so a NaN minimum charge silently
        becomes *no minimum charge* — the silent-substitution class the
        equipment typed-config boundary rejects through the `from_typed`
        finite walk. The required-field face already raises (a null for a
        non-Option `rate_per_kwh` fails deserialization); the optional-field
        face must meet the same loud fate."""
        tariff = _make_simple_tou_builder().build()
        base = tariff.to_dict()

        # Control: a finite minimum charge round-trips.
        d = dict(base, minimum_charge=8.0)
        assert ElectricTariff.from_dict(d).to_dict()["minimum_charge"] == 8.0

        # The defect: non-finite values must raise, not silently default.
        for bad in (float("nan"), float("inf"), float("-inf")):
            with pytest.raises(ValueError):
                ElectricTariff.from_dict(dict(base, minimum_charge=bad))

    def test_to_dict_has_expected_keys(self) -> None:
        tariff = _make_simple_tou_builder().build()
        d = tariff.to_dict()
        assert "name" in d
        assert "tou_schedule" in d
        assert "energy_rates" in d
        assert "fixed_charges" in d


class TestFromJson:
    def test_from_json_string(self) -> None:
        import json

        original = _make_simple_tou_builder().build()
        json_str = json.dumps(original.to_dict())
        restored = ElectricTariff.from_json(json_str)
        assert original == restored


class TestExportModes:
    def test_net_metering(self) -> None:
        tariff = (
            _make_simple_tou_builder()
            .set_export_net_metering()
            .build()
        )
        d = tariff.to_dict()
        assert d["export_rate"]["mode"] == "NetMetering"

    def test_flat_rate(self) -> None:
        tariff = (
            _make_simple_tou_builder()
            .set_export_flat_rate(0.08)
            .build()
        )
        d = tariff.to_dict()
        assert d["export_rate"]["mode"] == {"FlatRate": pytest.approx(0.08)}

    def test_net_billing(self) -> None:
        tariff = (
            _make_simple_tou_builder()
            .set_export_net_billing([
                {"period_name": "on-peak", "season": "summer", "rate": 0.20},
            ])
            .build()
        )
        d = tariff.to_dict()
        assert d["export_rate"]["mode"] == "NetBilling"
        assert len(d["export_rate"]["tou_credits"]) == 1


class TestGasTariffBuilder:
    def test_build_gas_tariff(self) -> None:
        tariff = (
            GasTariff.builder()
            .set_name("Gas Baseline")
            .set_tiered_rates("winter", [25.0, 50.0], [1.05, 1.35, 1.85])
            .set_tiered_rates("summer", [15.0], [0.95, 1.25])
            .set_fixed_charges(monthly_usd=10.0)
            .build()
        )
        assert tariff.name == "Gas Baseline"
        d = tariff.to_dict()
        assert len(d["tiered_rates"]) == 2

    def test_gas_chaining(self) -> None:
        b = GasTariff.builder()
        assert isinstance(b, GasTariffBuilder)
        b = b.set_name("Test Gas")
        assert isinstance(b, GasTariffBuilder)
        b = b.set_tiered_rates("all", [], [1.00])
        assert isinstance(b, GasTariffBuilder)
        # Verify build succeeds with flat rate (empty thresholds)
        tariff = b.build()
        assert tariff.name == "Test Gas"

    def test_gas_roundtrip(self) -> None:
        original = (
            GasTariff.builder()
            .set_name("RT Gas")
            .set_tiered_rates("all", [30.0], [0.80, 1.10])
            .build()
        )
        d = original.to_dict()
        restored = GasTariff.from_dict(d)
        assert original == restored

    def test_gas_repr(self) -> None:
        tariff = (
            GasTariff.builder()
            .set_name("Repr Gas")
            .set_tiered_rates("all", [], [1.00])
            .build()
        )
        r = repr(tariff)
        assert "Repr Gas" in r
        assert "tiered_rates=1" in r


class TestFromUrdbJson:
    def test_from_urdb_json(self) -> None:
        tariff = ElectricTariff.from_urdb_json("tests/fixtures/urdb/flat_rate.json")
        assert isinstance(tariff, ElectricTariff)
        d = tariff.to_dict()
        assert len(d["tou_schedule"]) >= 1
        rates = d["energy_rates"]
        assert len(rates) >= 1
        assert any(r["rate_per_kwh"] > 0 for r in rates)


class TestSetTariffOnDwelling:
    def test_set_tariff_and_step(self) -> None:
        tariff = _make_simple_tou_builder().build()
        dw = make_dwelling(duration_s=300, time_res_s=60)
        dw.initialize()
        dw.set_electric_tariff(tariff)
        dw.step()


class TestCrossMidnightWindow:
    def test_wrapping_window(self) -> None:
        tariff = (
            ElectricTariff.builder()
            .set_name("Night TOU")
            .add_tou_period(
                "night",
                [{"day": "any", "start_hour": 22, "end_hour": 6}],
                "all",
            )
            .add_tou_period(
                "day",
                [{"day": "any", "start_hour": 6, "end_hour": 22}],
                "all",
            )
            .add_energy_rate("night", "all", 0.05)
            .add_energy_rate("day", "all", 0.20)
            .build()
        )
        d = tariff.to_dict()
        assert len(d["tou_schedule"]) == 2
        assert tariff.name == "Night TOU"
