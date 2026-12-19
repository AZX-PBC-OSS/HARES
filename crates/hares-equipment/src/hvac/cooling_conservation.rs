//! Shared fixtures for the declared-load-fraction sweep over the cooling
//! equipment classes.
//!
//! Every cooling class wraps [`crate::hvac::air_conditioner::CoolingCore`],
//! so the served extensive surfaces (thermal and humidity ports, telemetry,
//! `CoreOutput`) are the same shape across the wrappers. These helpers
//! capture one cooling step's surfaces and assert a positive declared fraction
//! delivers the full nameplate (the fraction is a `Standby` gate, not a scale)
//! while the intensive COP stays invariant, so the central/room AC sweep and
//! the heat-pump cooler sweep share one contract.

use std::time::Duration;

use hares_types::{EnvironmentState, OperatingMode, PortSlots, ZoneId, telemetry_keys as tk};

use crate::Equipment;

/// One cooling step's served extensive channels and intensive outcomes.
/// Every named extensive channel must equal its `space_fraction = 1.0`
/// value at a positive fraction; the intensive `cop` must stay invariant.
pub(crate) struct CoolingStepSample {
    channels: Vec<(&'static str, f64)>,
    /// `(zone, sensible_gain_w, latent_gain_w)` for every thermal port the
    /// step wrote, so a ducted unit's conditioned, basement and duct-zone
    /// `DuctLoss` surfaces are each covered.
    thermal_ports: Vec<(ZoneId, f64, f64)>,
    /// `(zone, moisture_mass_flow_kg_s)` for every humidity port the step
    /// wrote.
    humidity_ports: Vec<(ZoneId, f64)>,
    core_thermal_w: f64,
    core_sensible_w: f64,
    core_latent_w: f64,
    cop: Option<f64>,
    /// The registered SHR, `None` when the step registered none (a zero
    /// fraction). The value is intensive and must stay invariant.
    shr: Option<f64>,
    mode: Option<OperatingMode>,
}

/// Run one cooling step and capture its served surfaces. The caller supplies
/// an environment the thermostat calls cooling in; the returned sample carries
/// the committed operating mode for the fraction-aware assertions.
pub(crate) fn sample_cooling_step(
    eq: &mut dyn Equipment,
    environment: &EnvironmentState,
) -> CoolingStepSample {
    eq.update_control(environment);
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(environment, Duration::from_secs(60), &mut ports)
        .expect("the cooling step runs");
    let tel = eq.telemetry();
    let thermal_ports = ports
        .thermal
        .iter()
        .map(|t| (t.zone, t.sensible_gain_w, t.latent_gain_w))
        .collect();
    let humidity_ports = ports
        .humidity
        .iter()
        .map(|h| (h.zone, h.moisture_mass_flow_kg_s))
        .collect();
    let co = eq.core_output();
    // The served output must satisfy the core contract at every fraction,
    // including the zero-fraction Standby step.
    hares_types::validate_core_contract(eq.descriptor(), co, &mut Vec::new())
        .expect("a cooling step's core output must satisfy the contract");
    CoolingStepSample {
        channels: vec![
            (
                "COIL_SENSIBLE_COOLING_W",
                tel.get(tk::COIL_SENSIBLE_COOLING_W).unwrap_or(0.0),
            ),
            (
                "COIL_LATENT_COOLING_W",
                tel.get(tk::COIL_LATENT_COOLING_W).unwrap_or(0.0),
            ),
            (
                "SENSIBLE_COOLING_W",
                tel.get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0),
            ),
            (
                "LATENT_COOLING_W",
                tel.get(tk::LATENT_COOLING_W).unwrap_or(0.0),
            ),
            ("LATENT_GAINS_W", tel.get(tk::LATENT_GAINS_W).unwrap_or(0.0)),
            ("FAN_HEAT_W", tel.get(tk::FAN_HEAT_W).unwrap_or(0.0)),
            ("DUCT_LOSS_W", tel.get(tk::DUCT_LOSS_W).unwrap_or(0.0)),
            (
                "ECONOMIZER_FREE_COOLING_W",
                tel.get(tk::ECONOMIZER_FREE_COOLING_W).unwrap_or(0.0),
            ),
            (
                "ECONOMIZER_OA_FLOW_M3_S",
                tel.get(tk::ECONOMIZER_OA_FLOW_M3_S).unwrap_or(0.0),
            ),
            ("ELECTRIC_KW", tel.get(tk::ELECTRIC_KW).unwrap_or(0.0)),
            ("COMPRESSOR_KW", tel.get(tk::COMPRESSOR_KW).unwrap_or(0.0)),
            ("FAN_KW", tel.get(tk::FAN_KW).unwrap_or(0.0)),
            ("CRANKCASE_KW", tel.get(tk::CRANKCASE_KW).unwrap_or(0.0)),
            ("MAIN_POWER_KW", tel.get(tk::MAIN_POWER_KW).unwrap_or(0.0)),
            ("PUMP_POWER_KW", tel.get(tk::PUMP_POWER_KW).unwrap_or(0.0)),
            (
                "EBM_BASELINE_POWER_KW",
                tel.get(tk::EBM_BASELINE_POWER_KW).unwrap_or(0.0),
            ),
            ("PORT_ELECTRIC_W", ports.electrical.net_active_w()),
            ("PORT_REACTIVE_VAR", ports.electrical.reactive_power_var),
            (
                "CORE_ELECTRIC_W",
                co.flows
                    .electric_w
                    .map(|power| power.net_consumption_w())
                    .unwrap_or(0.0),
            ),
            (
                "CORE_REACTIVE_VAR",
                co.flows.reactive_power_var.unwrap_or(0.0),
            ),
            (
                "CORE_MAIN_POWER_W",
                co.performance.main_power_w.unwrap_or(0.0),
            ),
            (
                "NOMINAL_ELECTRIC_DRAW_W",
                eq.nominal_electric_draw_w().unwrap_or(0.0),
            ),
        ],
        thermal_ports,
        humidity_ports,
        core_thermal_w: co.flows.thermal_output_w.unwrap_or(0.0),
        core_sensible_w: co.flows.sensible_cooling_w.unwrap_or(0.0),
        core_latent_w: co.flows.latent_cooling_w.unwrap_or(0.0),
        cop: co.performance.cop,
        shr: tel.get(tk::SHR),
        mode: co.state.operating_mode,
    }
}

pub(crate) fn channel(sample: &CoolingStepSample, name: &str) -> f64 {
    sample
        .channels
        .iter()
        .find(|(channel_name, _)| *channel_name == name)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("the sample must carry the {name} channel"))
}

/// Assert the declared load fraction no longer scales the served surface:
/// a sample at `0 < sf <= 1.0` delivers the same extensive output as the
/// `sf = 1.0` reference (up to 100 percent of the nameplate) with the
/// intensive COP and SHR invariant, and a `sf == 0.0` sample resolves to
/// `Standby` with no served output.
pub(crate) fn assert_cooling_delivers_full_nameplate(
    reference: &CoolingStepSample,
    sample: &CoolingStepSample,
    sf: f64,
    label: &str,
) {
    // The full-fraction reference must actually serve cooling and draw power
    // on every principal meter and telemetry surface, or the invariance and
    // zero-fraction assertions would pass vacuously on all-zero surfaces.
    // Fan channels are fixture-specific: a zero-fan unit validly leaves them
    // zero, while fixtures whose units have fans assert them through
    // `must_be_nonzero` before calling this helper.
    assert_eq!(
        reference.mode,
        Some(OperatingMode::Cooling),
        "{label}: the full-fraction reference must run in Cooling"
    );
    assert!(
        channel(reference, "COIL_SENSIBLE_COOLING_W") > 1.0
            && channel(reference, "COIL_LATENT_COOLING_W") > 1.0,
        "{label}: the full-fraction reference must serve coil cooling"
    );
    for name in [
        "SENSIBLE_COOLING_W",
        "LATENT_COOLING_W",
        "LATENT_GAINS_W",
        "ELECTRIC_KW",
        "COMPRESSOR_KW",
        "MAIN_POWER_KW",
        "PORT_ELECTRIC_W",
        "PORT_REACTIVE_VAR",
        "CORE_ELECTRIC_W",
        "CORE_REACTIVE_VAR",
        "CORE_MAIN_POWER_W",
        "EBM_BASELINE_POWER_KW",
        "NOMINAL_ELECTRIC_DRAW_W",
    ] {
        let value = channel(reference, name);
        assert!(
            value.abs() > 1e-6,
            "{label}: the full-fraction reference must exercise {name}, got {value}"
        );
    }
    assert!(
        reference.core_thermal_w < -1.0
            && reference.core_sensible_w < -1.0
            && reference.core_latent_w < -1.0,
        "{label}: the full-fraction reference must deliver sensible and latent cooling"
    );
    assert!(
        !reference.thermal_ports.is_empty()
            && reference
                .thermal_ports
                .iter()
                .all(|(_, sensible, latent)| sensible.abs() > 1.0 && latent.abs() > 1.0),
        "{label}: every declared thermal port must carry the reference's sensible and latent cooling"
    );
    if channel(reference, "DUCT_LOSS_W").abs() > 1e-6 {
        assert!(
            reference.thermal_ports.len() >= 2,
            "{label}: a ducted reference must carry both conditioned and duct-zone ports"
        );
    }
    assert!(
        !reference.humidity_ports.is_empty()
            && reference
                .humidity_ports
                .iter()
                .all(|(_, flow)| flow.abs() > 1e-12),
        "{label}: every declared humidity port must carry the reference's moisture removal"
    );

    if sf <= 0.0 {
        // A zero fraction is held in Standby: no served surface is written.
        for (name, value) in &sample.channels {
            assert!(
                value.abs() <= 1e-12,
                "{label}: a zero-fraction step must write nothing to {name}, got {value}"
            );
        }
        for (name, value) in [
            ("CoreOutput.flows.thermal_output_w", sample.core_thermal_w),
            (
                "CoreOutput.flows.sensible_cooling_w",
                sample.core_sensible_w,
            ),
            ("CoreOutput.flows.latent_cooling_w", sample.core_latent_w),
        ] {
            assert!(
                value.abs() <= 1e-12,
                "{label}: a zero-fraction step must write nothing to {name}, got {value}"
            );
        }
        for (zone, sensible, latent) in &sample.thermal_ports {
            assert!(
                sensible.abs() <= 1e-12 && latent.abs() <= 1e-12,
                "{label}: a zero-fraction step writes no thermal heat, got \
                 zone {zone:?} sensible={sensible} latent={latent}"
            );
        }
        for (zone, flow) in &sample.humidity_ports {
            assert!(
                flow.abs() <= 1e-12,
                "{label}: a zero-fraction step removes no moisture, got \
                 zone {zone:?} flow={flow}"
            );
        }
        assert_eq!(
            sample.cop, None,
            "{label}: COP must be undefined at space_fraction 0"
        );
        assert_eq!(
            sample.shr, None,
            "{label}: SHR must stay unregistered at space_fraction 0"
        );
        assert_eq!(
            sample.mode,
            Some(OperatingMode::Standby),
            "{label}: a zero-fraction cooling call resolves to Standby"
        );
        return;
    }

    // A positive fraction delivers the full nameplate: every extensive
    // channel equals the reference, unscaled.
    for ((name, reference_value), (_, value)) in reference.channels.iter().zip(&sample.channels) {
        assert!(
            (value - reference_value).abs() <= 1e-6,
            "{label}: {name} must not scale with space_fraction {sf}: \
             reference={reference_value}, got={value}"
        );
    }

    assert_eq!(
        reference.thermal_ports.len(),
        sample.thermal_ports.len(),
        "{label}: the same thermal ports must be written at every fraction"
    );
    for ((zone, reference_sensible, reference_latent), (sample_zone, sensible, latent)) in
        reference.thermal_ports.iter().zip(&sample.thermal_ports)
    {
        assert_eq!(
            zone, sample_zone,
            "{label}: the thermal ports must be written to the same zones"
        );
        for (name, reference_value, value) in [
            ("sensible", reference_sensible, sensible),
            ("latent", reference_latent, latent),
        ] {
            assert!(
                (value - reference_value).abs() <= 1e-6,
                "{label}: zone {zone:?} thermal {name} must not scale with \
                 space_fraction {sf}: reference={reference_value}, got={value}"
            );
        }
    }

    assert_eq!(
        reference.humidity_ports.len(),
        sample.humidity_ports.len(),
        "{label}: the same humidity ports must be written at every fraction"
    );
    for ((zone, reference_flow), (sample_zone, flow)) in
        reference.humidity_ports.iter().zip(&sample.humidity_ports)
    {
        assert_eq!(
            zone, sample_zone,
            "{label}: the humidity ports must be written to the same zones"
        );
        assert!(
            (flow - reference_flow).abs() <= 1e-12,
            "{label}: zone {zone:?} humidity must not scale with space_fraction {sf}: \
             reference={reference_flow}, got={flow}"
        );
    }

    for (name, reference_value, value) in [
        (
            "CoreOutput.flows.thermal_output_w",
            reference.core_thermal_w,
            sample.core_thermal_w,
        ),
        (
            "CoreOutput.flows.sensible_cooling_w",
            reference.core_sensible_w,
            sample.core_sensible_w,
        ),
        (
            "CoreOutput.flows.latent_cooling_w",
            reference.core_latent_w,
            sample.core_latent_w,
        ),
    ] {
        assert!(
            (value - reference_value).abs() <= 1e-6,
            "{label}: {name} must not scale with space_fraction {sf}: \
             reference={reference_value}, got={value}"
        );
    }

    let reference_cop = reference
        .cop
        .expect("the full-fraction step registers a COP");
    let cop = sample.cop.expect("a served step registers a COP");
    assert!(
        (cop - reference_cop).abs() <= 1e-9,
        "{label}: COP must stay invariant under space_fraction {sf}: \
         reference={reference_cop}, got={cop}"
    );
    assert_eq!(
        sample.shr, reference.shr,
        "{label}: SHR is intensive and must stay invariant under space_fraction {sf}"
    );
    assert!(
        sample.shr.is_some(),
        "{label}: SHR stays registered while cooling is served"
    );
    assert_eq!(
        sample.mode,
        Some(OperatingMode::Cooling),
        "{label}: a served cooling step stays in Cooling"
    );
}
