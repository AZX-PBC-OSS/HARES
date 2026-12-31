//! Short-window Fast-profile zero-ULP pins: representative 14-day BESTEST
//! fixtures (conditioned and free-float) locked bitwise to their exact Fast
//! outputs. Kept separate from the Accurate zero-ULP lock in `mod.rs`: Fast
//! has no shared default with Accurate, cannot re-baseline itself, and any
//! movement fails closed with the expected and observed hex bits.

use hares_input::PhysicsProfile;

use super::fixture_window::{WindowResponse, run_window_with_profile, template_toml};

const WINTER_START: &str = "2023-01-06T00:00:00-07:00";
const SUMMER_START: &str = "2023-07-01T00:00:00-07:00";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastPinWindow {
    Conditioned600Winter,
    Conditioned600Summer,
    FreeFloat600Winter,
    FreeFloat600Summer,
}

impl FastPinWindow {
    fn fixture(self) -> &'static str {
        match self {
            Self::Conditioned600Winter | Self::Conditioned600Summer => "600",
            Self::FreeFloat600Winter | Self::FreeFloat600Summer => "600ff",
        }
    }

    fn start_time(self) -> &'static str {
        match self {
            Self::Conditioned600Winter | Self::FreeFloat600Winter => WINTER_START,
            Self::Conditioned600Summer | Self::FreeFloat600Summer => SUMMER_START,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Conditioned600Winter => "conditioned 600 winter",
            Self::Conditioned600Summer => "conditioned 600 summer",
            Self::FreeFloat600Winter => "free-float 600FF winter",
            Self::FreeFloat600Summer => "free-float 600FF summer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastPinMetric {
    PeakTempC,
    MinTempC,
    MeanTempC,
    HeatingKwh,
    CoolingKwh,
}

impl FastPinMetric {
    const ALL: [Self; 5] = [
        Self::PeakTempC,
        Self::MinTempC,
        Self::MeanTempC,
        Self::HeatingKwh,
        Self::CoolingKwh,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::PeakTempC => "peak_temp_c",
            Self::MinTempC => "min_temp_c",
            Self::MeanTempC => "mean_temp_c",
            Self::HeatingKwh => "heating_kwh",
            Self::CoolingKwh => "cooling_kwh",
        }
    }
}

fn metric_value(response: &WindowResponse, metric: FastPinMetric) -> f64 {
    match metric {
        FastPinMetric::PeakTempC => response.peak_temp_c,
        FastPinMetric::MinTempC => response.min_temp_c,
        FastPinMetric::MeanTempC => response.mean_temp_c,
        FastPinMetric::HeatingKwh => response.heating_kwh,
        FastPinMetric::CoolingKwh => response.cooling_kwh,
    }
}

/// The explicit-material Fast zero-ULP pins for the representative 14-day
/// BESTEST windows, one exact `f64::to_bits()` value per metric. Re-measure a
/// pin only with a deliberate, reviewed Fast physics change.
fn fast_zero_ulp_pin(window: FastPinWindow, metric: FastPinMetric) -> u64 {
    use FastPinMetric::*;
    match (window, metric) {
        (FastPinWindow::Conditioned600Winter, PeakTempC) => 0x403b000000000003,
        (FastPinWindow::Conditioned600Winter, MinTempC) => 0x4033fffffffffffd,
        (FastPinWindow::Conditioned600Winter, MeanTempC) => 0x403636fbf13d3d35,
        (FastPinWindow::Conditioned600Winter, HeatingKwh) => 0x40746e190dbf3927,
        (FastPinWindow::Conditioned600Winter, CoolingKwh) => 0x406fe591318fc108,
        (FastPinWindow::Conditioned600Summer, PeakTempC) => 0x403b000000000003,
        (FastPinWindow::Conditioned600Summer, MinTempC) => 0x4033ffffffffffff,
        (FastPinWindow::Conditioned600Summer, MeanTempC) => 0x4038f43b31e79008,
        (FastPinWindow::Conditioned600Summer, HeatingKwh) => 0x40130dc5d4cf0971,
        (FastPinWindow::Conditioned600Summer, CoolingKwh) => 0x406f24564feaa783,
        (FastPinWindow::FreeFloat600Winter, PeakTempC) => 0x404f1b2fb8e5e852,
        (FastPinWindow::FreeFloat600Winter, MinTempC) => 0xc01bf8521ea57526,
        (FastPinWindow::FreeFloat600Winter, MeanTempC) => 0x4033d128f48ec414,
        (FastPinWindow::FreeFloat600Winter, HeatingKwh) => 0x0000000000000000,
        (FastPinWindow::FreeFloat600Winter, CoolingKwh) => 0x0000000000000000,
        (FastPinWindow::FreeFloat600Summer, PeakTempC) => 0x404955288f961974,
        (FastPinWindow::FreeFloat600Summer, MinTempC) => 0x4031f87fa3f0358c,
        (FastPinWindow::FreeFloat600Summer, MeanTempC) => 0x4040842a2c0d1908,
        (FastPinWindow::FreeFloat600Summer, HeatingKwh) => 0x0000000000000000,
        (FastPinWindow::FreeFloat600Summer, CoolingKwh) => 0x0000000000000000,
    }
}

fn assert_fast_pins(window: FastPinWindow) {
    let template = template_toml(window.fixture());
    let response =
        run_window_with_profile(&template, window.start_time(), 3600, PhysicsProfile::Fast);
    let mut failures = Vec::new();
    for metric in FastPinMetric::ALL {
        let value = metric_value(&response, metric);
        let pinned = fast_zero_ulp_pin(window, metric);
        let bits = value.to_bits();
        if bits != pinned {
            failures.push(format!(
                "window={} metric={} moved off its Fast zero-ULP pin: expected \
                 0x{pinned:016x} ({}), got 0x{bits:016x} ({}). Re-measure the Fast \
                 pin deliberately only with a reviewed physics change.",
                window.label(),
                metric.label(),
                f64::from_bits(pinned),
                value
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "Fast short-window zero-ULP pin violations:\n{}",
        failures.join("\n")
    );
}

#[test]
fn conditioned_600_winter_fast_fortnight_is_bitwise_pinned() {
    assert_fast_pins(FastPinWindow::Conditioned600Winter);
}

#[test]
fn conditioned_600_summer_fast_fortnight_is_bitwise_pinned() {
    assert_fast_pins(FastPinWindow::Conditioned600Summer);
}

#[test]
fn free_float_600_winter_fast_fortnight_is_bitwise_pinned() {
    assert_fast_pins(FastPinWindow::FreeFloat600Winter);
}

#[test]
fn free_float_600_summer_fast_fortnight_is_bitwise_pinned() {
    assert_fast_pins(FastPinWindow::FreeFloat600Summer);
}
