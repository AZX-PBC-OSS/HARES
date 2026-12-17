//! Duct distribution and multi-zone heat fraction routing for HVAC equipment.
//!
//! Extracted from `hvac_core.rs` to isolate zone heat routing from speed
//! staging and thermostat control. No speed or staging knowledge here.

use hares_types::{
    HaresError, PortContribution, PortDeclaration, PortSlots, ThermalCategory, ZoneId,
};
use tracing::warn;

use super::hvac_core::HvacEquipment;

impl HvacEquipment {
    /// Effective duct distribution system efficiency (DSE) in `[0.0, 1.0]`.
    ///
    /// When `duct_zone_id` equals the served zone, duct losses stay inside the
    /// conditioned space and loop back to the served zone, so effective DSE is
    /// `1.0`. Otherwise returns `duct_dse.clamp(0.0, 1.0)`.
    #[must_use]
    pub fn effective_duct_dse(&self) -> f64 {
        match (self.config.zone_id, self.config.duct_zone_id) {
            (Some(served), Some(duct)) if served == duct => 1.0,
            _ => self.config.duct_dse.clamp(0.0, 1.0),
        }
    }

    /// Compute `zone_heat_fractions` from `duct_dse` and `duct_zone_id`.
    ///
    /// Fractions are absolute multipliers on pre-DSE capacity:
    ///   - conditioned zone: `effective_dse * (1 - basement_frac)`
    ///   - basement zone (if any): `effective_dse * basement_frac`
    ///   - duct zone (if any and different from conditioned): `1.0 - effective_dse`
    ///
    /// OCHRE HVAC.py lines 188-197.
    pub fn update_zone_heat_fractions(&mut self) -> crate::Result<()> {
        let served_zone = self.config.served_zone()?;
        // When ducts are located within the conditioned space, losses loop back to
        // the same zone (effectively DSE = 1.0). Route full served capacity there.
        if self.config.duct_zone_id == Some(served_zone) && self.config.duct_dse < 1.0 {
            warn!(
                duct_dse = self.config.duct_dse,
                zone_id = %served_zone,
                "duct_zone == conditioned_zone with DSE < 1.0; \
                 treating as DSE=1.0 (losses stay in conditioned space)"
            );
        }
        let effective_dse = self.effective_duct_dse();
        let basement_frac = self.config.basement_heat_frac.clamp(0.0, 1.0);

        let conditioned_frac = effective_dse * (1.0 - basement_frac);
        self.config.zone_heat_fractions = vec![(served_zone, conditioned_frac)];

        if basement_frac > 0.0
            && let Some(basement_zone) = self.config.basement_zone_id
            && basement_zone != served_zone
        {
            self.config
                .zone_heat_fractions
                .push((basement_zone, effective_dse * basement_frac));
        }

        if effective_dse < 1.0
            && let Some(duct_zone) = self.config.duct_zone_id
            && duct_zone != served_zone
        {
            self.config
                .zone_heat_fractions
                .push((duct_zone, 1.0 - effective_dse));
        }

        // Deduplicate zone entries when basement_zone == duct_zone: merge by
        // summing fractions so downstream code sees exactly one entry per zone.
        self.deduplicate_zone_heat_fractions();
        Ok(())
    }

    /// Merge zone_heat_fractions entries with the same ZoneId by summing their
    /// fractions. Preserves order of first occurrence.
    fn deduplicate_zone_heat_fractions(&mut self) {
        if self.config.zone_heat_fractions.len() <= 1 {
            return;
        }
        let mut merged: Vec<(ZoneId, f64)> =
            Vec::with_capacity(self.config.zone_heat_fractions.len());
        for &(zone, frac) in &self.config.zone_heat_fractions {
            if let Some(entry) = merged.iter_mut().find(|(z, _)| *z == zone) {
                entry.1 += frac;
            } else {
                merged.push((zone, frac));
            }
        }
        self.config.zone_heat_fractions = merged;
    }

    /// Whether the assembled routing delivers any of this unit's thermal
    /// output to its served zone. The interlock's ideal-delivery predicate
    /// reads this rather than mistaking a non-zero coil solve for indoor
    /// delivery when DSE or another zone split routes all of it elsewhere.
    ///
    /// A non-positive or non-finite effective DSE routes nothing into the
    /// served zone regardless of the cached heat fractions, so the gate reads
    /// DSE directly instead of trusting fractions that may have been computed
    /// before the DSE changed.
    pub(crate) fn has_served_zone_delivery(&self) -> bool {
        self.effective_duct_dse() > 0.0
            && self.config.zone_id.is_some_and(|served| {
                self.config
                    .zone_heat_fractions
                    .iter()
                    .any(|&(zone, fraction)| zone == served && fraction > 0.0)
            })
    }

    /// Distribute pre-DSE capacity across zones using absolute `zone_heat_fractions`.
    ///
    /// Each fraction is a direct multiplier on `sensible_gain_w` / `latent_gain_w`.
    /// Callers must pass the served pre-DSE capacity after the bus availability
    /// scaling.
    pub fn write_zone_thermal_contributions(
        &self,
        ports: &mut PortSlots,
        sensible_gain_w: f64,
        latent_gain_w: f64,
        category: ThermalCategory,
    ) -> crate::Result<()> {
        if self.config.zone_heat_fractions.is_empty() {
            return Err(HaresError::Equipment(
                "write_zone_thermal_contributions called before update_zone_heat_fractions".into(),
            ));
        }

        let fractions: &[(ZoneId, f64)] = &self.config.zone_heat_fractions;

        let mut accumulate = |zone, fraction, effective_category| -> crate::Result<()> {
            if fraction > 0.0 {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: sensible_gain_w * fraction,
                    radiant_gain_w: 0.0,
                    latent_gain_w: latent_gain_w * fraction,
                    category: effective_category,
                })?;
            }
            Ok(())
        };
        for &(zone, fraction) in fractions {
            // A duct zone distinct from the served zone carries DuctLoss. When
            // it is also the basement zone, its merged fraction includes
            // post-DSE delivery, which must retain the caller's category.
            if self.config.duct_zone_id.is_some_and(|dz| dz == zone)
                && Some(zone) != self.config.zone_id
            {
                let duct_fraction = 1.0 - self.effective_duct_dse();
                let delivered_fraction = fraction - duct_fraction;
                if delivered_fraction > 0.0 {
                    accumulate(zone, delivered_fraction, category)?;
                }
                accumulate(zone, duct_fraction, ThermalCategory::DuctLoss)?;
            } else {
                accumulate(zone, fraction, category)?;
            }
        }
        Ok(())
    }

    /// Apply effective duct distribution system efficiency (DSE) to a capacity value.
    pub fn apply_duct_dse(&self, capacity_w: f64) -> f64 {
        capacity_w * self.effective_duct_dse()
    }

    /// Invert [`Self::apply_duct_dse`]: recover the pre-DSE capacity that
    /// [`Self::write_zone_thermal_contributions`] must multiply by
    /// `effective_duct_dse()` to deliver `zone_load_w` to the served zone.
    ///
    /// Ideal-mode control solves for post-DSE served-zone sensible demand, so
    /// ducted equipment must invert that demand before sizing its coil, PLR,
    /// or backup stage. A unity DSE returns `zone_load_w` unchanged (0-ULP). A
    /// positive DSE below 1.0 divides, capping a division overflow (from a
    /// subnormal positive DSE) at `zone_load_w.signum() * f64::MAX`. A
    /// non-positive or non-finite DSE, or a non-finite `zone_load_w`, fails
    /// closed to `0.0` so an invalid routing never inflates a capacity command.
    #[must_use]
    #[inline]
    pub fn pre_dse_capacity_w(&self, zone_load_w: f64) -> f64 {
        let dse = self.effective_duct_dse();
        if dse <= 0.0 || !dse.is_finite() || !zone_load_w.is_finite() {
            return 0.0;
        }
        if dse >= 1.0 {
            return zone_load_w;
        }
        let gross_w = zone_load_w / dse;
        if gross_w.is_finite() {
            gross_w
        } else {
            zone_load_w.signum() * f64::MAX
        }
    }

    /// Rebuild thermal port declarations to include all zones referenced by
    /// `zone_heat_fractions`. Call after `update_zone_heat_fractions()` in init
    /// so that the port list matches the zones that will receive contributions.
    ///
    /// `needs_humidity` gates the `PortType::Humidity` declaration. Only
    /// equipment that writes `PortContribution::Humidity` (air conditioners,
    /// heat pump coolers) should pass `true`; heating-only equipment passes
    /// `false` to avoid spurious `HumidityAccumulator` allocations.
    pub fn rebuild_thermal_ports(&self, ports: &mut Vec<PortDeclaration>, needs_humidity: bool) {
        use hares_types::PortType;
        ports.retain(|p| p.port_type != PortType::Thermal && p.port_type != PortType::Humidity);
        for &(zone, _) in &self.config.zone_heat_fractions {
            ports.push(PortDeclaration::thermal(zone));
            if needs_humidity {
                ports.push(PortDeclaration::humidity(zone));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hares_types::ZoneId;

    use super::super::hvac_core::{HvacEquipment, HvacEquipmentType};

    fn make_hvac() -> HvacEquipment {
        HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1))
    }

    /// DSE is a direct capacity multiplier: 10000 * 0.80 = 8000 W.
    #[test]
    fn duct_dse_scales_capacity() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.80;
        let result = hvac.apply_duct_dse(10_000.0);
        assert!(
            (result - 8_000.0).abs() < 1e-9,
            "expected 8000 W, got {result}"
        );
    }

    /// DSE = 1.0, no basement, no duct zone: conditioned zone gets 100%.
    #[test]
    fn zone_heat_fractions_single_zone_no_duct_loss() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.config.basement_heat_frac = 0.0;
        hvac.config.duct_zone_id = None;
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(hvac.config.zone_heat_fractions.len(), 1);
        let (zone, frac) = hvac.config.zone_heat_fractions[0];
        assert_eq!(zone, ZoneId(1));
        assert!(
            (frac - 1.0).abs() < 1e-12,
            "conditioned zone fraction must be 1.0, got {frac}"
        );
    }

    /// DSE = 0.85, basement_heat_frac = 0.30, with basement and duct zones.
    /// conditioned: 0.85 * (1 - 0.30) = 0.595
    /// basement:    0.85 * 0.30 = 0.255
    /// duct:        1.0 - 0.85 = 0.15
    #[test]
    fn zone_heat_fractions_with_basement() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.85;
        hvac.config.basement_heat_frac = 0.30;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(hvac.config.zone_heat_fractions.len(), 3);

        let cond = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(1))
            .unwrap()
            .1;
        let bsmt = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(2))
            .unwrap()
            .1;
        let duct = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(3))
            .unwrap()
            .1;

        assert!(
            (cond - 0.595).abs() < 1e-9,
            "conditioned fraction: expected 0.595, got {cond}"
        );
        assert!(
            (bsmt - 0.255).abs() < 1e-9,
            "basement fraction: expected 0.255, got {bsmt}"
        );
        assert!(
            (duct - 0.15).abs() < 1e-9,
            "duct fraction: expected 0.15, got {duct}"
        );

        let total = cond + bsmt + duct;
        assert!(
            (total - 1.0).abs() < 1e-9,
            "fractions must sum to 1.0, got {total}"
        );
    }

    /// DSE = 1.0 means no duct losses, so no duct zone entry should appear.
    #[test]
    fn duct_dse_one_no_duct_zone_entry() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let has_duct = hvac
            .config
            .zone_heat_fractions
            .iter()
            .any(|&(z, _)| z == ZoneId(3));
        assert!(
            !has_duct,
            "DSE=1.0 must not produce a duct zone entry, got {:?}",
            hvac.config.zone_heat_fractions
        );
    }

    /// When duct_zone_id == zone_id (ducts are within the conditioned space), no heat
    /// is lost externally -- the conditioned zone must receive the full gross capacity.
    #[test]
    fn update_zone_heat_fractions_same_duct_zone() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.85;
        hvac.config.basement_heat_frac = 0.0;
        hvac.config.duct_zone_id = Some(ZoneId(1));
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(
            hvac.config.zone_heat_fractions.len(),
            1,
            "duct_zone == indoor_zone must produce exactly one zone entry; \
             got {:?}",
            hvac.config.zone_heat_fractions
        );
        let (zone, frac) = hvac.config.zone_heat_fractions[0];
        assert_eq!(zone, ZoneId(1));
        assert!(
            (frac - 1.0).abs() < 1e-9,
            "conditioned fraction must be 1.0 when ducts are within the conditioned space, got {frac}"
        );
    }

    /// `effective_duct_dse` and `apply_duct_dse` return unity when ducts sit in
    /// the served zone and otherwise return `duct_dse.clamp(0.0, 1.0)`.
    #[test]
    fn effective_duct_dse_returns_one_for_same_zone_and_clamps_otherwise() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.80;

        hvac.config.duct_zone_id = None;
        assert!((hvac.effective_duct_dse() - 0.80).abs() < 1e-12);
        assert!((hvac.apply_duct_dse(10_000.0) - 8_000.0).abs() < 1e-9);

        hvac.config.duct_zone_id = Some(ZoneId(3));
        assert!((hvac.effective_duct_dse() - 0.80).abs() < 1e-12);
        assert!((hvac.apply_duct_dse(10_000.0) - 8_000.0).abs() < 1e-9);

        hvac.config.duct_zone_id = Some(ZoneId(1));
        assert!((hvac.effective_duct_dse() - 1.0).abs() < 1e-12);
        assert!((hvac.apply_duct_dse(10_000.0) - 10_000.0).abs() < 1e-9);

        hvac.config.duct_zone_id = None;
        hvac.config.duct_dse = 1.25;
        assert!((hvac.effective_duct_dse() - 1.0).abs() < 1e-12);
        hvac.config.duct_dse = -0.10;
        assert!(hvac.effective_duct_dse().abs() < 1e-12);
    }

    /// `pre_dse_capacity_w` inverts `apply_duct_dse`: the pre-DSE capacity it
    /// returns lands back on the requested post-DSE load after the served-zone
    /// fraction is applied.
    #[test]
    fn pre_dse_capacity_w_inverts_apply_duct_dse() {
        let mut hvac = make_hvac();

        // A power-of-two DSE inverts bit-identically.
        hvac.config.duct_dse = 0.5;
        let pre = hvac.pre_dse_capacity_w(4_000.0);
        assert_eq!(pre.to_bits(), 8_000.0f64.to_bits());
        assert_eq!(hvac.apply_duct_dse(pre).to_bits(), 4_000.0f64.to_bits());

        // A non-power-of-two DSE inverts to the pre-DSE capacity the served
        // zone needs.
        hvac.config.duct_dse = 0.80;
        let pre = hvac.pre_dse_capacity_w(4_000.0);
        assert!(
            (pre - 5_000.0).abs() < 1e-9,
            "expected 5000 W pre-DSE, got {pre}"
        );
        assert!((hvac.apply_duct_dse(pre) - 4_000.0).abs() < 1e-9);
    }

    /// A unity or better DSE leaves the load unchanged bit-for-bit, including
    /// the same-zone duct shortcut that forces DSE to 1.0.
    #[test]
    fn pre_dse_capacity_w_is_bit_identical_at_unity_dse() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        for load in [0.0, 4_000.0, 12_345.678, -9_000.0] {
            assert_eq!(
                hvac.pre_dse_capacity_w(load).to_bits(),
                load.to_bits(),
                "unity DSE must return {load} unchanged"
            );
        }

        // Clamping above unity preserves the same bit identity.
        hvac.config.duct_dse = 1.25;
        let load = 12_345.678;
        assert_eq!(hvac.pre_dse_capacity_w(load).to_bits(), load.to_bits());

        // Ducts in the served zone are unity DSE even with a configured DSE
        // below 1.0.
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(1));
        for load in [0.0, 4_000.0, -9_000.0] {
            assert_eq!(hvac.pre_dse_capacity_w(load).to_bits(), load.to_bits());
        }
    }

    /// Zero, non-finite DSE, and non-finite loads fail closed to zero rather
    /// than inflating a capacity command.
    #[test]
    fn pre_dse_capacity_w_fails_closed_for_invalid_inputs() {
        let mut hvac = make_hvac();

        hvac.config.duct_dse = 0.0;
        assert_eq!(hvac.pre_dse_capacity_w(4_000.0), 0.0);

        hvac.config.duct_dse = -0.2;
        assert_eq!(hvac.pre_dse_capacity_w(4_000.0), 0.0);

        hvac.config.duct_dse = f64::NAN;
        assert_eq!(hvac.pre_dse_capacity_w(4_000.0), 0.0);

        for dse in [0.8, 1.0] {
            hvac.config.duct_dse = dse;
            for load in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert_eq!(hvac.pre_dse_capacity_w(load), 0.0, "dse={dse}, load={load}");
            }
        }
    }

    /// A subnormal positive DSE drives the division to infinity; the helper
    /// caps the result at the load's sign times `f64::MAX` instead.
    #[test]
    fn pre_dse_capacity_w_caps_subnormal_division_overflow() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = f64::from_bits(1);

        assert_eq!(hvac.pre_dse_capacity_w(1.0), f64::MAX);
        assert_eq!(hvac.pre_dse_capacity_w(-1.0), -f64::MAX);
    }

    /// The delivery gate fails closed whenever the effective DSE is not
    /// positive, even if cached heat fractions still show served-zone delivery.
    #[test]
    fn has_served_zone_delivery_requires_positive_effective_dse() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();
        assert!(hvac.has_served_zone_delivery());

        // Mutating DSE after the fractions were cached must still fail closed.
        hvac.config.duct_dse = 0.0;
        assert!(!hvac.has_served_zone_delivery());

        hvac.config.duct_dse = -0.2;
        assert!(!hvac.has_served_zone_delivery());

        hvac.config.duct_dse = f64::NAN;
        assert!(!hvac.has_served_zone_delivery());

        // The same-zone duct shortcut restores unity DSE delivery.
        hvac.config.duct_dse = 0.0;
        hvac.config.duct_zone_id = Some(ZoneId(1));
        assert!(hvac.has_served_zone_delivery());
    }

    /// write_zone_thermal_contributions with a positive sensible gain (heating).
    /// DSE=1.0, single zone → conditioned zone must receive the full gain.
    #[test]
    fn write_zone_thermal_contributions_heating() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let sensible_w = 8_000.0_f64;
        let latent_w = 0.0_f64;
        hvac.write_zone_thermal_contributions(
            &mut ports,
            sensible_w,
            latent_w,
            ThermalCategory::HvacHeating,
        )
        .expect("write must succeed for declared zone");

        let acc = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (acc.sensible_gain_w - sensible_w).abs() < 1e-9,
            "zone 1 sensible gain: expected {sensible_w} W, got {}",
            acc.sensible_gain_w
        );
        assert!(
            acc.latent_gain_w.abs() < 1e-9,
            "zone 1 latent gain must be zero, got {}",
            acc.latent_gain_w
        );
    }

    /// write_zone_thermal_contributions with a negative sensible gain (cooling).
    /// The sign must pass through unchanged -- cooling is a negative heat contribution.
    #[test]
    fn write_zone_thermal_contributions_cooling() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let sensible_w = -9_000.0_f64; // negative = cooling load removed
        let latent_w = -1_500.0_f64;
        hvac.write_zone_thermal_contributions(
            &mut ports,
            sensible_w,
            latent_w,
            ThermalCategory::HvacCooling,
        )
        .expect("write must succeed for declared zone");

        let acc = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (acc.sensible_gain_w - sensible_w).abs() < 1e-9,
            "cooling sensible must be negative: expected {sensible_w} W, got {}",
            acc.sensible_gain_w
        );
        assert!(
            acc.sensible_gain_w < 0.0,
            "cooling sensible gain must be negative, got {}",
            acc.sensible_gain_w
        );
        assert!(
            (acc.latent_gain_w - latent_w).abs() < 1e-9,
            "cooling latent: expected {latent_w} W, got {}",
            acc.latent_gain_w
        );
    }

    /// DSE=0.7, duct zone receives DuctLoss category.
    #[test]
    fn duct_zone_tagged_duct_loss() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write ok");

        let duct_acc = ports.thermal.iter().find(|a| a.zone == ZoneId(2)).unwrap();
        assert!(
            (duct_acc.sensible_for_category(ThermalCategory::DuctLoss) - 3_000.0).abs() < 1e-9,
            "duct zone must receive 3_000 W as DuctLoss"
        );
        assert!(
            duct_acc
                .sensible_for_category(ThermalCategory::HvacHeating)
                .abs()
                < 1e-12,
            "duct zone must NOT have HvacHeating"
        );
    }

    /// Conditioned zone keeps the caller's category (HvacHeating), not DuctLoss.
    #[test]
    fn conditioned_zone_not_tagged_duct_loss() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write ok");

        let cond_acc = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (cond_acc.sensible_for_category(ThermalCategory::HvacHeating) - 7_000.0).abs() < 1e-9,
            "conditioned zone must receive 7_000 W as HvacHeating"
        );
        assert!(
            cond_acc
                .sensible_for_category(ThermalCategory::DuctLoss)
                .abs()
                < 1e-12,
            "conditioned zone must NOT have DuctLoss"
        );
    }

    /// When basement_zone == duct_zone, deduplication merges into a single entry.
    #[test]
    fn basement_equals_duct_zone_merges() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.8;
        hvac.config.basement_heat_frac = 0.2;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(2)); // same as basement
        hvac.update_zone_heat_fractions().unwrap();

        // conditioned: 0.8 * 0.8 = 0.64
        // basement:    0.8 * 0.2 = 0.16
        // duct:        0.2
        // merged zone 2: 0.16 + 0.2 = 0.36
        assert_eq!(
            hvac.config.zone_heat_fractions.len(),
            2,
            "basement==duct must produce 2 entries (not 3); got {:?}",
            hvac.config.zone_heat_fractions
        );
        let merged_frac = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(2))
            .unwrap()
            .1;
        assert!(
            (merged_frac - 0.36).abs() < 1e-9,
            "merged zone 2 fraction must be 0.36, got {merged_frac}"
        );
        let total: f64 = hvac.config.zone_heat_fractions.iter().map(|(_, f)| f).sum();
        assert!(
            (total - 1.0).abs() < 1e-9,
            "fractions must sum to 1.0, got {total}"
        );
    }

    /// When basement_zone == duct_zone, the merged entry receives the correct
    /// total watts without confusing delivered basement heat with duct loss.
    #[test]
    fn basement_equals_duct_zone_write_zone_contributions() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac(); // conditioned = ZoneId(1)
        hvac.config.duct_dse = 0.8;
        hvac.config.basement_heat_frac = 0.2;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(2)); // same as basement
        hvac.update_zone_heat_fractions().unwrap();

        // conditioned: 0.8 * 0.8 = 0.64
        // merged zone 2: basement delivery (0.8*0.2=0.16) + duct loss (0.2).
        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };

        let gross_w = 10_000.0;
        hvac.write_zone_thermal_contributions(
            &mut ports,
            gross_w,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write must succeed");

        // Conditioned zone: 10000 * 0.64 = 6400 W as HvacHeating
        let cond = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (cond.sensible_for_category(ThermalCategory::HvacHeating) - 6_400.0).abs() < 1e-9,
            "conditioned zone must receive 6400 W HvacHeating, got {}",
            cond.sensible_for_category(ThermalCategory::HvacHeating)
        );

        // Only the 2000 W duct-loss share is DuctLoss. The 1600 W post-DSE
        // basement delivery remains HvacHeating even though both shares occupy
        // one merged zone-fraction entry.
        let merged = ports.thermal.iter().find(|a| a.zone == ZoneId(2)).unwrap();
        assert!(
            (merged.sensible_for_category(ThermalCategory::DuctLoss) - 2_000.0).abs() < 1e-9,
            "merged zone 2 must receive 2000 W as DuctLoss, got {}",
            merged.sensible_for_category(ThermalCategory::DuctLoss)
        );
        assert!(
            (merged.sensible_for_category(ThermalCategory::HvacHeating) - 1_600.0).abs() < 1e-9,
            "merged zone 2 must retain 1600 W as HvacHeating, got {}",
            merged.sensible_for_category(ThermalCategory::HvacHeating)
        );

        // Total watts are physically correct: 6400 + 3600 = 10000
        let total = cond.sensible_gain_w + merged.sensible_gain_w;
        assert!(
            (total - gross_w).abs() < 1e-9,
            "total watts must equal gross capacity {gross_w}, got {total}"
        );
    }

    /// Cooling system with finished basement: basement_heat_frac should be 0.0
    /// (cooling doesn't route to basement). Verify no basement zone entry.
    #[test]
    fn cooling_finished_basement_no_basement_frac() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.config.duct_dse = 0.85;
        hvac.config.basement_heat_frac = 0.0; // cooling systems don't route to basement
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let has_basement = hvac
            .config
            .zone_heat_fractions
            .iter()
            .any(|&(z, _)| z == ZoneId(2));
        assert!(
            !has_basement,
            "cooling with basement_heat_frac=0 must not route to basement; got {:?}",
            hvac.config.zone_heat_fractions
        );
        assert_eq!(
            hvac.config.zone_heat_fractions.len(),
            2,
            "expected conditioned + duct zones only; got {:?}",
            hvac.config.zone_heat_fractions
        );
    }

    /// After update_zone_heat_fractions with duct zone, rebuild_thermal_ports
    /// must include the duct zone in port declarations.
    #[test]
    fn port_declaration_includes_duct_zone_after_init() {
        use hares_types::{PortDeclaration, PortType};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        hvac.rebuild_thermal_ports(&mut ports, true);

        // Should have electrical + thermal(1) + thermal(3)
        let thermal_ports: Vec<_> = ports
            .iter()
            .filter(|p| p.port_type == PortType::Thermal)
            .collect();
        assert_eq!(
            thermal_ports.len(),
            2,
            "must have thermal ports for conditioned + duct zone; got {:?}",
            thermal_ports
        );
        assert!(
            thermal_ports.iter().any(|p| p.zone == Some(ZoneId(1))),
            "conditioned zone thermal port missing"
        );
        assert!(
            thermal_ports.iter().any(|p| p.zone == Some(ZoneId(3))),
            "duct zone thermal port missing"
        );
        // Non-thermal ports must be preserved.
        assert!(
            ports.iter().any(|p| p.port_type == PortType::Electrical),
            "electrical port must be preserved after rebuild"
        );
    }

    /// rebuild_thermal_ports with needs_humidity=false must produce only
    /// Thermal declarations — no Humidity entries.
    #[test]
    fn rebuild_thermal_ports_without_humidity_omits_humidity_declarations() {
        use hares_types::{PortDeclaration, PortType};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        hvac.rebuild_thermal_ports(&mut ports, false);

        let has_humidity = ports.iter().any(|p| p.port_type == PortType::Humidity);
        assert!(
            !has_humidity,
            "needs_humidity=false must not produce Humidity declarations; got {:?}",
            ports
        );

        let thermal_count = ports
            .iter()
            .filter(|p| p.port_type == PortType::Thermal)
            .count();
        assert_eq!(
            thermal_count, 1,
            "must retain exactly one Thermal declaration for the conditioned zone"
        );
    }

    /// rebuild_thermal_ports with needs_humidity=true must include Humidity
    /// declarations alongside Thermal for every zone_heat_fractions entry.
    #[test]
    fn rebuild_thermal_ports_with_humidity_includes_humidity_declarations() {
        use hares_types::{PortDeclaration, PortType};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.85;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        hvac.rebuild_thermal_ports(&mut ports, true);

        let humidity_zones: Vec<_> = ports
            .iter()
            .filter(|p| p.port_type == PortType::Humidity)
            .map(|p| p.zone)
            .collect();
        assert_eq!(
            humidity_zones.len(),
            2,
            "must have Humidity for conditioned + duct zone; got {:?}",
            humidity_zones
        );
        assert!(
            humidity_zones.contains(&Some(ZoneId(1))),
            "conditioned zone humidity port missing"
        );
        assert!(
            humidity_zones.contains(&Some(ZoneId(3))),
            "duct zone humidity port missing"
        );

        let thermal_count = ports
            .iter()
            .filter(|p| p.port_type == PortType::Thermal)
            .count();
        assert_eq!(
            thermal_count, 2,
            "must have Thermal for both zones alongside Humidity"
        );
    }

    /// Regression test: every HvacEquipmentType that is known to write
    /// PortContribution::Humidity passes needs_humidity=true (and therefore
    /// produces Humidity port declarations). Every type that does not write
    /// Humidity passes false and produces no Humidity declarations.
    #[test]
    fn hvac_equipment_types_declare_humidity_only_when_writing_it() {
        use hares_types::{PortDeclaration, PortType};

        use super::super::hvac_core::HvacEquipmentType;

        // Equipment types that write PortContribution::Humidity (air conditioners
        // and heat pump coolers). All other HVAC equipment is heating-only and
        // does not write humidity.
        let humidity_writers: &[HvacEquipmentType] = &[
            HvacEquipmentType::AcCooler,
            HvacEquipmentType::AshpHeatPumpCooling,
            HvacEquipmentType::MiniSplitCool,
            HvacEquipmentType::GshpHeatPumpCooling,
            HvacEquipmentType::WshpHeatPumpCooling,
        ];

        // Heating-only types that call rebuild_thermal_ports (via furnace, boiler,
        // or heat pump heater init). They never write PortContribution::Humidity.
        let non_writers: &[HvacEquipmentType] = &[
            HvacEquipmentType::GasFurnace,
            HvacEquipmentType::ElectricFurnace,
            HvacEquipmentType::AshpHeatPumpOnly,
            HvacEquipmentType::AshpHeatPumpAux,
            HvacEquipmentType::MiniSplitHeat,
            HvacEquipmentType::GshpHeatPumpHeating,
            HvacEquipmentType::WshpHeatPumpHeating,
            HvacEquipmentType::Baseboard,
            HvacEquipmentType::Boiler,
            HvacEquipmentType::Other,
        ];

        for &eq_type in humidity_writers {
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            hvac.config.zone_heat_fractions = vec![(ZoneId(1), 1.0)];
            let mut ports = vec![PortDeclaration::thermal(ZoneId(1))];
            hvac.rebuild_thermal_ports(&mut ports, true);

            let has_humidity = ports.iter().any(|p| p.port_type == PortType::Humidity);
            assert!(
                has_humidity,
                "{eq_type:?} writes Humidity but humidity port declaration missing"
            );
        }

        for &eq_type in non_writers {
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            hvac.config.zone_heat_fractions = vec![(ZoneId(1), 1.0)];
            let mut ports = vec![PortDeclaration::thermal(ZoneId(1))];
            hvac.rebuild_thermal_ports(&mut ports, false);

            let has_humidity = ports.iter().any(|p| p.port_type == PortType::Humidity);
            assert!(
                !has_humidity,
                "{eq_type:?} does not write Humidity but humidity port declaration present"
            );
        }
    }
}
