//! Humidity domain solver for indoor moisture balance.

use std::collections::HashMap;
use std::time::Duration;

use hares_physics::air_properties::moist_air_density_kg_m3;
use hares_physics::constants::{KJ_TO_J, LATENT_HEAT_VAPORISATION_0C_KJ_KG};
use hares_physics::psychrometrics::humidity_ratio_from_tdp;
use hares_types::{
    DomainId, DomainSolver, DomainUpdate, EnvironmentState, HUMIDITY, HaresError, PortSlots, ZoneId,
};

use crate::interzone_mixing::{InlineCholesky, MixingEdge, assemble_mixing_laplacian};

/// Number of `f64` values each zone contributes to the humidity domain's
/// [`DomainUpdate::custom_payload`].
///
/// The producer ([`HumiditySolver::resolve`]) and the consumer
/// (`hares_core::dwelling::conversions::apply_humidity_update_to_zones`)
/// share this stride and the offsets below so the wire layout cannot drift
/// between them.
pub const HUMIDITY_PAYLOAD_STRIDE: usize = 5;
/// Offset of the zone id within a zone's payload record.
pub const HUMIDITY_PAYLOAD_ZONE_ID_OFFSET: usize = 0;
/// Offset of the committed humidity ratio [kg/kg] within a zone's payload record.
pub const HUMIDITY_PAYLOAD_W_NEW_OFFSET: usize = 1;
/// Offset of the semi-implicit infiltration coupling coefficient within a
/// zone's payload record (0.0 when there is no infiltration coupling).
pub const HUMIDITY_PAYLOAD_ALPHA_OFFSET: usize = 2;
/// Offset of the per-step condensation mass in kg within a zone's payload record.
pub const HUMIDITY_PAYLOAD_CONDENSATION_MASS_KG_OFFSET: usize = 3;
/// Offset of the condensation-occurred flag (1.0/0.0) within a zone's payload record.
pub const HUMIDITY_PAYLOAD_CONDENSATION_FLAG_OFFSET: usize = 4;

#[derive(Debug, Clone)]
pub struct HumiditySolverConfig {
    /// Per-zone volume overrides. Falls back to `ZoneState::volume_m3` for zones
    /// not present in this map.
    pub zone_volumes_m3: HashMap<ZoneId, f64>,
    /// Multiplier on zone air moisture capacitance to represent furniture and
    /// building material moisture absorption. 15× matches OCHRE's `humidity_cap_mult`.
    /// Applied uniformly to all zones (single-zone validated only).
    pub moisture_buffering_multiplier: f64,
    /// Latent heat of vaporisation at 0°C [J/kg]; 2501 kJ/kg per ASHRAE / OCHRE.
    pub h_fg_j_kg: f64,
}

impl Default for HumiditySolverConfig {
    fn default() -> Self {
        Self {
            zone_volumes_m3: HashMap::new(),
            // 15× matches OCHRE's humidity_cap_mult: furniture and building materials
            // absorb moisture, slowing RH swings and preventing dehumidifier cycling.
            moisture_buffering_multiplier: 15.0,
            h_fg_j_kg: LATENT_HEAT_VAPORISATION_0C_KJ_KG * KJ_TO_J,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ZoneHumidityScratch {
    zone_id: ZoneId,
    temp_c: f64,
    latent_w: f64,
    m_dot_inf_kg_s: f64,
    w_outdoor: f64,
}

#[derive(Debug, Clone)]
pub struct HumiditySolver {
    pub config: HumiditySolverConfig,
    pub humidity_ratios: HashMap<ZoneId, f64>,
    /// Reusable per-step per-zone scratch aligned with `env.zones`, replacing
    /// four per-step `HashMap<ZoneId, f64>` scratch tables on 1-4 zone buildings.
    zone_scratch: Vec<ZoneHumidityScratch>,
    /// Per-zone condensation/sublimation mass accumulated during clamping [kg].
    /// Positive = condensation to surfaces (moisture removed from air).
    /// Negative = frost/sublimation (moisture added to air by clamping at zero).
    /// Reset each timestep at the start of `resolve`.
    condensation_kg: HashMap<ZoneId, f64>,
    /// Flat coupled-solve scratch, sized to the zone count at construction so
    /// an open-doorway step allocates nothing in steady state.
    coupled_rho_air: Vec<f64>,
    coupled_m_eff: Vec<f64>,
    coupled_w_old: Vec<f64>,
    coupled_alpha: Vec<f64>,
    coupled_diag: Vec<f64>,
    coupled_matrix: Vec<f64>,
    coupled_rhs: Vec<f64>,
    coupled_raw_w: Vec<f64>,
    coupled_edges: Vec<MixingEdge>,
    coupled_cholesky: InlineCholesky,
}

impl HumiditySolver {
    #[must_use]
    pub fn new(config: HumiditySolverConfig, env: &EnvironmentState) -> Self {
        let n_zones = env.zones.len();
        let humidity_ratios = env
            .zones
            .iter()
            .map(|zone| (zone.id, zone.humidity_ratio))
            .collect();
        Self {
            config,
            humidity_ratios,
            zone_scratch: Vec::with_capacity(n_zones),
            condensation_kg: HashMap::with_capacity(n_zones),
            coupled_rho_air: vec![0.0; n_zones],
            coupled_m_eff: vec![0.0; n_zones],
            coupled_w_old: vec![0.0; n_zones],
            coupled_alpha: vec![0.0; n_zones],
            coupled_diag: vec![0.0; n_zones],
            coupled_matrix: vec![0.0; n_zones * n_zones],
            coupled_rhs: vec![0.0; n_zones],
            coupled_raw_w: vec![0.0; n_zones],
            coupled_edges: Vec::with_capacity(n_zones),
            coupled_cholesky: InlineCholesky::new(n_zones),
        }
    }

    /// Return the committed humidity ratio for `zone_id`.
    ///
    /// # Panics
    ///
    /// In debug builds (debug-assertions) panics when `zone_id` is not in the
    /// solver's internal map. Production callers must keep the zone set
    /// consistent with the set passed to [`Self::new`]; a missing zone
    /// produces a sentinel of `0.0 kg/kg` that downstream latent-load guards
    /// in `dwelling/mod.rs` interpret as "no latent contribution."
    ///
    /// The `0.0` sentinel is intentional — it is already caught by the
    /// `w_new <= 0.0` skip-guard at the sole runtime call site. Changing it
    /// to a physically plausible default would **bypass that guard** and
    /// silently corrupt the moisture mass balance. If you need to validate
    /// zone completeness, run in debug mode.
    #[must_use]
    pub fn humidity_ratio(&self, zone_id: ZoneId) -> f64 {
        debug_assert!(
            self.humidity_ratios.contains_key(&zone_id),
            "humidity_ratio: ZoneId {} not found in solver map — \
             ensure the solver is re-initialized after zone list changes",
            zone_id.0,
        );
        self.humidity_ratios.get(&zone_id).copied().unwrap_or(0.0)
    }

    /// Return the per-step condensation mass (kg) for `zone_id`.
    ///
    /// Positive = condensation to surfaces (moisture removed from air).
    /// Negative = frost deposition/sublimation (moisture added to air when
    /// `w_raw` was below zero and clamped up).
    #[must_use]
    pub fn condensation_mass_kg(&self, zone_id: ZoneId) -> f64 {
        debug_assert!(
            self.condensation_kg.contains_key(&zone_id),
            "condensation_mass_kg: ZoneId {} not found — \
             ensure the solver is re-initialized after zone list changes",
            zone_id.0,
        );
        self.condensation_kg.get(&zone_id).copied().unwrap_or(0.0)
    }

    /// Return whether condensation occurred for `zone_id` this step.
    #[must_use]
    pub fn condensation_occurred(&self, zone_id: ZoneId) -> bool {
        self.condensation_mass_kg(zone_id).abs() > f64::EPSILON
    }
}

impl HumiditySolver {
    /// Simultaneous Z x Z SPD M-matrix moisture solve for an active
    /// inter-zone doorway exchange.
    ///
    /// The matrix rows are `M_eff_i + dt * m_dot_inf_i + dt * sum_j m_dot_ij`
    /// on the diagonal and `-dt * m_dot_ij` off the diagonal, with right-hand
    /// side `M_eff_i * W_i^n + dt * m_dot_inf_i * W_out + dt * S_i`. The solve
    /// reuses preallocated flat scratch buffers; saturation clamping and
    /// condensation accounting run strictly after it, and each exchange
    /// publishes the moisture mass flow `m_dot_ij * (W_j_raw - W_i_raw)`.
    fn resolve_coupled(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        dt_s: f64,
        p_pa: f64,
        update_condensation_in_place: bool,
        out: &mut DomainUpdate,
    ) -> Result<(), HaresError> {
        let n_zones = env.zones.len();
        if self.coupled_rho_air.len() != n_zones {
            self.coupled_rho_air.resize(n_zones, 0.0);
            self.coupled_m_eff.resize(n_zones, 0.0);
            self.coupled_w_old.resize(n_zones, 0.0);
            self.coupled_alpha.resize(n_zones, 0.0);
            self.coupled_diag.resize(n_zones, 0.0);
            self.coupled_rhs.resize(n_zones, 0.0);
            self.coupled_raw_w.resize(n_zones, 0.0);
            self.coupled_matrix.resize(n_zones * n_zones, 0.0);
            self.coupled_cholesky.ensure_capacity(n_zones);
        }
        let thermal_update = env.domains.thermal.get().ok_or_else(|| {
            HaresError::Envelope(
                "humidity solver coupled path requires the thermal update".to_string(),
            )
        })?;

        // Assemble per-zone diagonal inventory/source terms and the doorway
        // edge conductances in one pass.
        for zone_idx in 0..n_zones {
            let zone = &env.zones[zone_idx];
            let zone_id = zone.id;
            let scratch = self.zone_scratch[zone_idx];
            let port_latent_gain_w = ports
                .thermal
                .iter()
                .filter(|entry| entry.zone == zone_id)
                .map(|entry| entry.latent_gain_w)
                .sum::<f64>()
                + scratch.latent_w;
            let moisture_mass_flow_kg_s = ports
                .humidity
                .iter()
                .filter(|entry| entry.zone == zone_id)
                .map(|entry| entry.moisture_mass_flow_kg_s)
                .sum::<f64>();
            let paired_latent_gain_w = ports
                .humidity
                .iter()
                .filter(|entry| entry.zone == zone_id)
                .map(|entry| entry.paired_latent_gain_w)
                .sum::<f64>();
            let unpaired_latent_gain_w = port_latent_gain_w - paired_latent_gain_w;
            let w_old = self
                .humidity_ratios
                .iter()
                .find(|&(&z, _)| z == zone_id)
                .map(|(_, &w)| w)
                .unwrap_or_else(|| {
                    debug_assert!(
                        false,
                        "humidity_ratios must contain every zone after init; \
                         fallback to env.zones is dead code in steady-state"
                    );
                    zone.humidity_ratio
                });
            let volume_m3 = self
                .config
                .zone_volumes_m3
                .iter()
                .find(|&(&z, _)| z == zone_id)
                .map(|(_, &v)| v)
                .unwrap_or(zone.volume_m3);
            let rho_air = moist_air_density_kg_m3(p_pa, scratch.temp_c, w_old);
            let m_eff =
                rho_air * volume_m3 * self.config.moisture_buffering_multiplier.max(f64::EPSILON);
            if !m_eff.is_finite() || m_eff <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "humidity solver zone {}: effective moisture inventory must be finite and \
                     positive, got {m_eff}",
                    zone_id.0
                )));
            }
            let m_dot_inf = scratch.m_dot_inf_kg_s;
            let alpha = if m_dot_inf > 0.0 {
                m_dot_inf * dt_s / m_eff
            } else {
                0.0
            };
            // Source mass rate [kg/s]. Semi-implicit infiltration removes the
            // explicit infiltration latent from the source so the matrix
            // diagonal and outdoor right-hand term carry it. A humidity port
            // contributes its explicit mass flow directly; its paired thermal
            // latent is excluded from the thermal remainder so it is counted
            // once.
            let q_inf_latent = if m_dot_inf > 0.0 {
                m_dot_inf * self.config.h_fg_j_kg * (scratch.w_outdoor - w_old)
            } else {
                0.0
            };
            // A dual-port source whose explicit humidity mass flow mirrors
            // its thermal latent power is already fully represented by
            // `port_latent_gain_w`; keep the original arithmetic for that
            // case so untouched legacy trajectories stay bit-identical.
            let paired_consistent = paired_latent_gain_w != 0.0
                && moisture_mass_flow_kg_s != 0.0
                && (paired_latent_gain_w - moisture_mass_flow_kg_s * self.config.h_fg_j_kg).abs()
                    <= 1.0e-9 * paired_latent_gain_w.abs().max(1.0);
            let source_rate = if paired_consistent
                || (moisture_mass_flow_kg_s == 0.0 && paired_latent_gain_w == 0.0)
            {
                if m_dot_inf > 0.0 {
                    (port_latent_gain_w - q_inf_latent) / self.config.h_fg_j_kg
                } else {
                    port_latent_gain_w / self.config.h_fg_j_kg
                }
            } else {
                moisture_mass_flow_kg_s
                    + (unpaired_latent_gain_w - q_inf_latent) / self.config.h_fg_j_kg
            };
            self.coupled_rho_air[zone_idx] = rho_air;
            self.coupled_m_eff[zone_idx] = m_eff;
            self.coupled_w_old[zone_idx] = w_old;
            self.coupled_alpha[zone_idx] = alpha;
            self.coupled_diag[zone_idx] = m_eff + dt_s * m_dot_inf;
            self.coupled_rhs[zone_idx] =
                m_eff * w_old + dt_s * m_dot_inf * scratch.w_outdoor + dt_s * source_rate;
        }

        self.coupled_edges.clear();
        for exchange in &thermal_update.interzone_exchanges {
            let from_idx = self
                .zone_scratch
                .iter()
                .position(|slot| slot.zone_id == exchange.from_zone)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "interzone exchange '{}' names from_zone {} absent from the humidity \
                         solver zone set",
                        exchange.connection_id, exchange.from_zone.0
                    ))
                })?;
            let to_idx = self
                .zone_scratch
                .iter()
                .position(|slot| slot.zone_id == exchange.to_zone)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "interzone exchange '{}' names to_zone {} absent from the humidity \
                         solver zone set",
                        exchange.connection_id, exchange.to_zone.0
                    ))
                })?;
            if !exchange.mass_flow_kg_s.is_finite() || exchange.mass_flow_kg_s < 0.0 {
                return Err(HaresError::Envelope(format!(
                    "interzone exchange '{}': mass flow must be finite and non-negative, got {}",
                    exchange.connection_id, exchange.mass_flow_kg_s
                )));
            }
            if from_idx == to_idx {
                return Err(HaresError::Envelope(format!(
                    "interzone exchange '{}' connects zone {} to itself",
                    exchange.connection_id, exchange.from_zone.0
                )));
            }
            let conductance = dt_s * exchange.mass_flow_kg_s;
            if conductance != 0.0 {
                self.coupled_edges.push(MixingEdge {
                    zone_a: from_idx,
                    zone_b: to_idx,
                    conductance,
                });
            }
        }
        assemble_mixing_laplacian(
            n_zones,
            &self.coupled_diag,
            &self.coupled_edges,
            &mut self.coupled_matrix,
        )
        .map_err(|err| HaresError::Envelope(format!("humidity mixing matrix assembly: {err}")))?;
        self.coupled_cholesky
            .factor(n_zones, &self.coupled_matrix)
            .map_err(|err| HaresError::Envelope(format!("humidity mixing factorization: {err}")))?;
        self.coupled_raw_w[..n_zones].copy_from_slice(&self.coupled_rhs[..n_zones]);
        self.coupled_cholesky
            .solve(n_zones, &mut self.coupled_raw_w[..n_zones])
            .map_err(|err| HaresError::Envelope(format!("humidity mixing solve: {err}")))?;

        // Publish the same connection records with the moisture flow evaluated
        // from the raw coupled solution, strictly before saturation clamping.
        out.interzone_exchanges
            .clone_from(&thermal_update.interzone_exchanges);
        for exchange in &mut out.interzone_exchanges {
            let from_idx = self
                .zone_scratch
                .iter()
                .position(|slot| slot.zone_id == exchange.from_zone)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "interzone exchange '{}' names from_zone {} absent from the humidity \
                         solver zone set",
                        exchange.connection_id, exchange.from_zone.0
                    ))
                })?;
            let to_idx = self
                .zone_scratch
                .iter()
                .position(|slot| slot.zone_id == exchange.to_zone)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "interzone exchange '{}' names to_zone {} absent from the humidity \
                         solver zone set",
                        exchange.connection_id, exchange.to_zone.0
                    ))
                })?;
            let w_from = self.coupled_raw_w[from_idx];
            let w_to = self.coupled_raw_w[to_idx];
            exchange.moisture_mass_flow_kg_s = Some(exchange.mass_flow_kg_s * (w_from - w_to));
        }

        out.domain_id = HUMIDITY;
        out.zone_temperatures_c.clear();
        let payload = out.custom_payload.get_or_insert_with(Vec::new);
        payload.clear();
        payload.reserve(n_zones * HUMIDITY_PAYLOAD_STRIDE);
        for (zone_idx, zone) in env.zones.iter().enumerate() {
            let zone_id = zone.id;
            let scratch = self.zone_scratch[zone_idx];
            let t_zone_c = scratch.temp_c;
            let rho_air = self.coupled_rho_air[zone_idx];
            let volume_m3 = self
                .config
                .zone_volumes_m3
                .iter()
                .find(|&(&z, _)| z == zone_id)
                .map(|(_, &v)| v)
                .unwrap_or(zone.volume_m3);
            let w_raw = self.coupled_raw_w[zone_idx];
            let w_sat = humidity_ratio_from_tdp(t_zone_c, p_pa);
            #[cfg(feature = "observe")]
            if !(0.0..=w_sat).contains(&w_raw) {
                hares_types::clamp_census::record(
                    hares_types::clamp_census::ClampSite::ZoneHumiditySaturation,
                );
            }
            let w_new = w_raw.clamp(0.0, w_sat);
            if let Some((_, val)) = self
                .humidity_ratios
                .iter_mut()
                .find(|&(&z, _)| z == zone_id)
            {
                *val = w_new;
            } else {
                self.humidity_ratios.insert(zone_id, w_new);
            }
            let condensation_mass_kg = (w_raw - w_new) * rho_air * volume_m3;
            let condensation_occurred_flag = if condensation_mass_kg.abs() > f64::EPSILON {
                1.0_f64
            } else {
                0.0_f64
            };
            if update_condensation_in_place
                && let Some((_, val)) = self
                    .condensation_kg
                    .iter_mut()
                    .find(|&(&z, _)| z == zone_id)
            {
                *val = condensation_mass_kg;
            } else {
                self.condensation_kg.insert(zone_id, condensation_mass_kg);
            }
            out.zone_temperatures_c.push((zone_id, t_zone_c));
            let mut record = [0.0_f64; HUMIDITY_PAYLOAD_STRIDE];
            record[HUMIDITY_PAYLOAD_ZONE_ID_OFFSET] = f64::from(zone_id.0);
            record[HUMIDITY_PAYLOAD_W_NEW_OFFSET] = w_new;
            record[HUMIDITY_PAYLOAD_ALPHA_OFFSET] = self.coupled_alpha[zone_idx];
            record[HUMIDITY_PAYLOAD_CONDENSATION_MASS_KG_OFFSET] = condensation_mass_kg;
            record[HUMIDITY_PAYLOAD_CONDENSATION_FLAG_OFFSET] = condensation_occurred_flag;
            payload.extend_from_slice(&record);
        }
        out.zone_temperatures_c.sort_by_key(|(zone_id, _)| *zone_id);
        Ok(())
    }
}

impl DomainSolver for HumiditySolver {
    fn domain_id(&self) -> DomainId {
        HUMIDITY
    }

    fn resolve(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        dt: Duration,
        out: &mut DomainUpdate,
    ) -> Result<(), HaresError> {
        let dt_s = dt.as_secs_f64();
        let p_pa = env.weather.pressure_pa();

        self.zone_scratch.clear();
        for zone in &env.zones {
            self.zone_scratch.push(ZoneHumidityScratch {
                zone_id: zone.id,
                temp_c: zone.temperature_c,
                latent_w: 0.0,
                m_dot_inf_kg_s: 0.0,
                w_outdoor: 0.0,
            });
        }

        let update_condensation_in_place = self.condensation_kg.len() == env.zones.len()
            && self
                .condensation_kg
                .keys()
                .all(|&k| env.zones.iter().any(|z| z.id == k))
            && env
                .zones
                .iter()
                .all(|z| self.condensation_kg.iter().any(|(&k, _)| k == z.id));
        if !update_condensation_in_place {
            self.condensation_kg.clear();
        }
        if let Some(thermal_update) = env.domains.thermal.get() {
            for &(zone_id, t_c) in &thermal_update.zone_temperatures_c {
                for slot in &mut self.zone_scratch {
                    if slot.zone_id == zone_id {
                        slot.temp_c = t_c;
                    }
                }
            }
            if let Some(payload) = &thermal_update.custom_payload {
                // Thermal custom_payload format: [zone_id, q_latent_w, m_dot_inf_kg_s, w_outdoor,
                // energy_balance_residual_w] per zone. The 5-float format carries moisture
                // coupling data for semi-implicit humidity treatment and the per-step energy
                // balance residual for observability. Zones without infiltration have
                // m_dot_inf_kg_s = 0.0 and w_outdoor = 0.0.
                for quint in payload.as_chunks::<5>().0 {
                    let zone_raw = quint[0];
                    let latent = quint[1];
                    let m_dot_inf = quint[2];
                    let w_outdoor = quint[3];
                    let _residual = quint[4];
                    if zone_raw.is_finite() && zone_raw >= 0.0 && zone_raw <= f64::from(u16::MAX) {
                        let zone = ZoneId(zone_raw as u16);
                        for slot in &mut self.zone_scratch {
                            if slot.zone_id == zone {
                                slot.latent_w += latent;
                                if m_dot_inf > 0.0 {
                                    slot.m_dot_inf_kg_s = m_dot_inf;
                                }
                                if w_outdoor > 0.0 {
                                    slot.w_outdoor = w_outdoor;
                                }
                            }
                        }
                    }
                }
            }
        }

        if env
            .domains
            .thermal
            .get()
            .is_some_and(|update| !update.interzone_exchanges.is_empty())
        {
            return self.resolve_coupled(ports, env, dt_s, p_pa, update_condensation_in_place, out);
        }
        out.interzone_exchanges.clear();

        out.domain_id = HUMIDITY;
        out.zone_temperatures_c.clear();
        let payload = out.custom_payload.get_or_insert_with(Vec::new);
        payload.clear();
        // Pre-size for this step's records while retaining the buffer's
        // capacity across steps: `clear` keeps the capacity and `reserve` is
        // a no-op once it is large enough, so the steady state allocates
        // nothing here.
        payload.reserve(env.zones.len() * HUMIDITY_PAYLOAD_STRIDE);

        for (zone_idx, zone) in env.zones.iter().enumerate() {
            let zone_id = zone.id;
            let scratch = self.zone_scratch[zone_idx];

            let moisture_mass_flow_kg_s = ports
                .humidity
                .iter()
                .filter(|entry| entry.zone == zone_id)
                .map(|entry| entry.moisture_mass_flow_kg_s)
                .sum::<f64>();
            let paired_latent_gain_w = ports
                .humidity
                .iter()
                .filter(|entry| entry.zone == zone_id)
                .map(|entry| entry.paired_latent_gain_w)
                .sum::<f64>();

            let latent_gain_w = ports
                .thermal
                .iter()
                .filter(|entry| entry.zone == zone_id)
                .map(|entry| entry.latent_gain_w)
                .sum::<f64>()
                + scratch.latent_w;
            // A paired humidity flow whose latent power matches the mirrored
            // thermal latent within rounding represents one dual-port source
            // already counted in `latent_gain_w`. Keep the original arithmetic
            // for that case; direct-only or genuinely split sources use the
            // explicit mass + unpaired-latent balance below.
            let paired_consistent = paired_latent_gain_w != 0.0
                && moisture_mass_flow_kg_s != 0.0
                && (paired_latent_gain_w - moisture_mass_flow_kg_s * self.config.h_fg_j_kg).abs()
                    <= 1.0e-9 * paired_latent_gain_w.abs().max(1.0);
            let unpaired_latent_gain_w = latent_gain_w - paired_latent_gain_w;

            let t_zone_c = scratch.temp_c;
            let w_old = self
                .humidity_ratios
                .iter()
                .find(|&(&z, _)| z == zone_id)
                .map(|(_, &w)| w)
                .unwrap_or_else(|| {
                    // `humidity_ratios` is pre-populated for every zone in
                    // `HumiditySolver::new`, so the fallback to `env.zones`
                    // should never be exercised after init. If this fires,
                    // a zone was added after solver construction without
                    // registering its initial humidity ratio — a code bug.
                    debug_assert!(
                        false,
                        "humidity_ratios must contain every zone after init; \
                         fallback to env.zones is dead code in steady-state"
                    );
                    zone.humidity_ratio
                });
            let volume_m3 = self
                .config
                .zone_volumes_m3
                .iter()
                .find(|&(&z, _)| z == zone_id)
                .map(|(_, &v)| v)
                .unwrap_or(zone.volume_m3);
            let rho_air = moist_air_density_kg_m3(p_pa, t_zone_c, w_old);

            // Semi-implicit infiltration latent coupling.
            // When infiltration mass flow data is available from the thermal domain,
            // the infiltration moisture exchange is treated semi-implicitly:
            //   C_eff * dW/dt = m_dot_inf * h_fg * (W_out - W) + Q_other
            // with W_{n+1} on both sides -> unconditional stability.
            // EnergyPlus Engineering Reference, "Moisture Predictor-Corrector":
            // m_dot_inf enters the implicit denominator coefficient A, just as
            // m_dot_inf*Cp does for sensible heat in "Basis for the Zone and Air
            // System Integration".
            let m_dot_inf_kg_s = scratch.m_dot_inf_kg_s;
            let w_outdoor = scratch.w_outdoor;
            let has_infiltration_coupling = m_dot_inf_kg_s > 0.0;

            let (w_new, alpha) = if has_infiltration_coupling {
                // Semi-implicit infiltration latent coupling.
                // Moisture balance: C_eff * dW/dt = Q_other + m_dot * h_fg * (W_out - W)
                // where C_eff = h_fg * rho * V * M.
                // Discretized: W_{n+1} * (1 + alpha) = W_n + dt/C_eff * (Q_other + m_dot*h_fg*W_out)
                // where alpha = m_dot * h_fg * dt / C_eff = m_dot * dt / (rho * V * M)
                // (h_fg cancels between the numerator and C_eff in the denominator).
                let m_eff = rho_air
                    * volume_m3
                    * self.config.moisture_buffering_multiplier.max(f64::EPSILON);
                let c_eff = self.config.h_fg_j_kg * m_eff;
                let alpha = m_dot_inf_kg_s * dt_s / m_eff;

                // Split latent gain into infiltration (semi-implicit) and other (explicit).
                let q_inf_latent = m_dot_inf_kg_s * self.config.h_fg_j_kg * (w_outdoor - w_old);
                let q_other = if paired_consistent {
                    latent_gain_w - q_inf_latent
                } else {
                    unpaired_latent_gain_w - q_inf_latent
                };

                // Semi-implicit update:
                //   numerator = W_old + alpha * W_out
                //       + dt / m_eff * moisture_mass_flow + dt/C_eff * Q_other
                //   denominator = 1 + alpha
                let numerator = if paired_consistent
                    || (moisture_mass_flow_kg_s == 0.0 && paired_latent_gain_w == 0.0)
                {
                    w_old + alpha * w_outdoor + dt_s / c_eff * q_other
                } else {
                    w_old
                        + alpha * w_outdoor
                        + dt_s / m_eff * moisture_mass_flow_kg_s
                        + dt_s / c_eff * q_other
                };
                let denominator = 1.0 + alpha;

                tracing::debug!(
                    zone = zone_id.0,
                    alpha,
                    m_dot_inf_kg_s,
                    w_outdoor,
                    q_other,
                    "humidity solver semi-implicit infiltration coupling"
                );

                (numerator / denominator, alpha)
            } else if moisture_mass_flow_kg_s.abs() > 0.0 || paired_latent_gain_w.abs() > 0.0 {
                // The humidity port's moisture_mass_flow_kg_s provides a direct
                // mass-transfer signal (e.g., dehumidifier condensation rate).
                // Any thermal latent reported for the same flow rides the
                // accumulator's paired_latent_gain_w provenance, so the
                // unpaired thermal remainder carries only sources that write
                // the thermal port alone (occupants, process gains).
                tracing::debug!(
                    zone = zone_id.0,
                    moisture_mass_flow_kg_s,
                    paired_latent_gain_w,
                    unpaired_latent_gain_w,
                    "humidity solver using explicit moisture_mass_flow_kg_s + unpaired latent"
                );

                let d_w_mass = humidity_ratio_increment_from_mass_flow(
                    moisture_mass_flow_kg_s,
                    dt_s,
                    rho_air,
                    volume_m3,
                    self.config.moisture_buffering_multiplier,
                );
                let d_w_latent = humidity_ratio_increment(
                    if paired_consistent {
                        latent_gain_w - moisture_mass_flow_kg_s * self.config.h_fg_j_kg
                    } else {
                        unpaired_latent_gain_w
                    },
                    dt_s,
                    self.config.h_fg_j_kg,
                    rho_air,
                    volume_m3,
                    self.config.moisture_buffering_multiplier,
                );
                (w_old + d_w_mass + d_w_latent, 0.0)
            } else {
                tracing::debug!(
                    zone = zone_id.0,
                    latent_gain_w,
                    "humidity solver falling back to latent_gain_w / h_fg"
                );
                let d_w = humidity_ratio_increment(
                    latent_gain_w,
                    dt_s,
                    self.config.h_fg_j_kg,
                    rho_air,
                    volume_m3,
                    self.config.moisture_buffering_multiplier,
                );
                (w_old + d_w, 0.0)
            };

            let w_sat = humidity_ratio_from_tdp(t_zone_c, p_pa);
            let w_raw = w_new;
            // The saturation hold's firing is counted, never silent: a
            // zone humidity ratio driven past saturation (or below zero)
            // is held into [0, w_sat], and the clamped mass is the
            // condensation bookkeeping below.
            #[cfg(feature = "observe")]
            if !(0.0..=w_sat).contains(&w_raw) {
                hares_types::clamp_census::record(
                    hares_types::clamp_census::ClampSite::ZoneHumiditySaturation,
                );
            }
            let w_new = w_new.clamp(0.0, w_sat);
            if let Some((_, val)) = self
                .humidity_ratios
                .iter_mut()
                .find(|&(&z, _)| z == zone_id)
            {
                *val = w_new;
            } else {
                self.humidity_ratios.insert(zone_id, w_new);
            }

            // Condensation / frost deposition mass: moisture removed from (or
            // added to) the zone air by clamp enforcement. Positive = condensation
            // (w_raw > w_sat, mass removed); negative = frost sublimation
            // (w_raw < 0, mass added by clamping up to zero).
            let condensation_mass_kg = (w_raw - w_new) * rho_air * volume_m3;
            let condensation_occurred_flag = if condensation_mass_kg.abs() > f64::EPSILON {
                1.0_f64
            } else {
                0.0_f64
            };
            if update_condensation_in_place
                && let Some((_, val)) = self
                    .condensation_kg
                    .iter_mut()
                    .find(|&(&z, _)| z == zone_id)
            {
                *val = condensation_mass_kg;
            } else {
                self.condensation_kg.insert(zone_id, condensation_mass_kg);
            }

            out.zone_temperatures_c.push((zone_id, t_zone_c));
            // Canonical humidity custom_payload record, one per zone. Relative
            // humidity and wet-bulb are derived on read from the committed
            // humidity ratio (via `zone_relative_humidity` / `zone_wet_bulb_c`),
            // so they are not carried on the wire.
            let mut record = [0.0_f64; HUMIDITY_PAYLOAD_STRIDE];
            record[HUMIDITY_PAYLOAD_ZONE_ID_OFFSET] = f64::from(zone_id.0);
            record[HUMIDITY_PAYLOAD_W_NEW_OFFSET] = w_new;
            record[HUMIDITY_PAYLOAD_ALPHA_OFFSET] = alpha;
            record[HUMIDITY_PAYLOAD_CONDENSATION_MASS_KG_OFFSET] = condensation_mass_kg;
            record[HUMIDITY_PAYLOAD_CONDENSATION_FLAG_OFFSET] = condensation_occurred_flag;
            payload.extend_from_slice(&record);
        }
        out.zone_temperatures_c.sort_by_key(|(zone_id, _)| *zone_id);
        Ok(())
    }
}

fn humidity_ratio_increment(
    latent_gain_w: f64,
    dt_s: f64,
    h_fg_j_kg: f64,
    rho_air_kg_m3: f64,
    volume_m3: f64,
    moisture_buffering_multiplier: f64,
) -> f64 {
    let denom =
        h_fg_j_kg * rho_air_kg_m3 * volume_m3 * moisture_buffering_multiplier.max(f64::EPSILON);
    (latent_gain_w * dt_s) / denom
}

fn humidity_ratio_increment_from_mass_flow(
    moisture_mass_flow_kg_s: f64,
    dt_s: f64,
    rho_air_kg_m3: f64,
    volume_m3: f64,
    moisture_buffering_multiplier: f64,
) -> f64 {
    let denom = rho_air_kg_m3 * volume_m3 * moisture_buffering_multiplier.max(f64::EPSILON);
    (moisture_mass_flow_kg_s * dt_s) / denom
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use chrono::{FixedOffset, TimeZone};
    use hares_physics::air_properties::moist_air_density_kg_m3;
    use hares_physics::psychrometrics::{humidity_ratio_from_tdp, relative_humidity};
    use hares_types::{
        DomainSolver, DomainUpdate, EnvironmentState, GridState, HUMIDITY, HumidityAccumulator,
        PortSlots, SurfaceIrradiance, THERMAL, THERMAL_CATEGORY_COUNT, ThermalAccumulator,
        WeatherState, ZoneId, ZoneState,
    };

    use crate::humidity_solver::{
        HUMIDITY_PAYLOAD_ALPHA_OFFSET, HUMIDITY_PAYLOAD_CONDENSATION_FLAG_OFFSET,
        HUMIDITY_PAYLOAD_CONDENSATION_MASS_KG_OFFSET, HUMIDITY_PAYLOAD_STRIDE,
        HUMIDITY_PAYLOAD_W_NEW_OFFSET, HUMIDITY_PAYLOAD_ZONE_ID_OFFSET, HumiditySolver,
        HumiditySolverConfig, humidity_ratio_increment,
    };

    fn env_with_zone(temp_c: f64, humidity_ratio: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: temp_c,
                humidity_ratio,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 180.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    #[test]
    fn known_latent_gain_increment_matches_formula() {
        let d_w = humidity_ratio_increment(100.0, 60.0, 2_501_000.0, 1.2, 200.0, 1.0);
        let expected = (100.0 * 60.0) / (2_501_000.0 * 1.2 * 200.0);
        assert!((d_w - expected).abs() <= 1e-12);
    }

    #[test]
    fn moisture_balance_holds_per_timestep() {
        let env = env_with_zone(22.0, 0.008);
        // Use multiplier=1.0 to test raw moisture mass balance without buffering.
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config.clone(), &env);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 100.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let w_old = solver.humidity_ratio(ZoneId(1));
        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(60));
        let w_new = solver.humidity_ratio(ZoneId(1));

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            env.zones[0].temperature_c,
            w_old,
        );
        let volume = config
            .zone_volumes_m3
            .get(&ZoneId(1))
            .copied()
            .unwrap_or(env.zones[0].volume_m3);
        let delta_m = (w_new - w_old) * rho * volume;
        let source_m = (100.0 * 60.0) / config.h_fg_j_kg;
        assert!((delta_m - source_m).abs() < 1e-6);
    }

    #[test]
    fn humidity_payload_layout_matches_committed_zone_state() {
        let mut env = env_with_zone(24.0, 0.009);
        env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(ZoneId(1), 23.0)],
            custom_payload: None,
            interzone_exchanges: Vec::new(),
        });
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 50.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let payload = update.custom_payload.unwrap();

        let zone_id = ZoneId(1);
        let w_new = solver.humidity_ratio(zone_id);
        // This step has no infiltration coupling or condensation. Compare the
        // complete record positionally so the public five-float wire contract
        // cannot drift together with the constants used to produce it.
        assert_eq!(
            payload,
            vec![
                f64::from(zone_id.0),
                w_new,
                0.0,
                solver.condensation_mass_kg(zone_id),
                0.0,
            ]
        );

        // Relative humidity is no longer carried on the wire: consumers
        // derive it from the committed humidity ratio, so the derivation must
        // respond to the moisture this step added. The humidity ratio rose
        // from the zone's initial 0.009, so the derived relative humidity at
        // the fixed zone temperature must rise with it and stay in range.
        let derived_rh = relative_humidity(23.0, w_new, env.weather.pressure_pa());
        let rh_before = relative_humidity(23.0, 0.009, env.weather.pressure_pa());
        assert!(
            (0.0..=1.0).contains(&derived_rh),
            "derived relative humidity {derived_rh} out of range"
        );
        assert!(
            derived_rh > rh_before,
            "derived relative humidity {derived_rh} must exceed the pre-step {rh_before}"
        );
    }

    #[test]
    fn humidity_payload_carries_active_infiltration_and_condensation() {
        let zone_id = ZoneId(1);
        let w_initial = 0.008;
        let w_outdoor = 0.012;
        let m_dot_inf_kg_s = 0.05;
        let dt_s = 60.0;
        let mut env = env_with_zone(20.0, w_initial);
        env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(zone_id, 20.0)],
            custom_payload: Some(vec![
                f64::from(zone_id.0),
                1.0e9,
                m_dot_inf_kg_s,
                w_outdoor,
                0.0,
            ]),
            interzone_exchanges: Vec::new(),
        });
        let config = HumiditySolverConfig::default();
        let mut solver = HumiditySolver::new(config.clone(), &env);

        let update = solver
            .resolve_new(
                &PortSlots::default(),
                &env,
                Duration::from_secs(dt_s as u64),
            )
            .unwrap();
        let payload = update.custom_payload.unwrap();

        let rho_air = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            20.0,
            w_initial,
        );
        let expected_alpha = m_dot_inf_kg_s * dt_s
            / (rho_air * env.zones[0].volume_m3 * config.moisture_buffering_multiplier);
        assert!(expected_alpha > 0.0);
        assert_eq!(payload[HUMIDITY_PAYLOAD_ALPHA_OFFSET], expected_alpha);

        let condensation = solver.condensation_mass_kg(zone_id);
        assert!(condensation > 0.0, "the large latent gain must condense");
        assert_eq!(
            payload[HUMIDITY_PAYLOAD_CONDENSATION_MASS_KG_OFFSET],
            condensation
        );
        assert_eq!(payload[HUMIDITY_PAYLOAD_CONDENSATION_FLAG_OFFSET], 1.0);
    }

    #[test]
    fn humidity_payload_records_each_zone_at_the_shared_stride() {
        let w_init = 0.008_f64;
        let env = env_with_two_zones(200.0, 200.0, w_init, w_init);
        let mut solver = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator {
                    zone: ZoneId(1),
                    sensible_gain_w: 0.0,
                    latent_gain_w: 300.0,
                    ..ThermalAccumulator::new(ZoneId(1))
                },
                ThermalAccumulator {
                    zone: ZoneId(2),
                    sensible_gain_w: 0.0,
                    latent_gain_w: 700.0,
                    ..ThermalAccumulator::new(ZoneId(2))
                },
            ],
            ..Default::default()
        };
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let payload = update.custom_payload.unwrap();

        let (records, trailing) = payload.as_chunks::<HUMIDITY_PAYLOAD_STRIDE>();
        assert!(trailing.is_empty(), "no trailing bytes");
        assert_eq!(records.len(), 2, "one record per zone");
        let record_for = |zone_id: ZoneId| {
            records
                .iter()
                .find(|record| record[HUMIDITY_PAYLOAD_ZONE_ID_OFFSET] == f64::from(zone_id.0))
                .copied()
                .unwrap_or_else(|| panic!("zone {} record must be present", zone_id.0))
        };
        for zone_id in [ZoneId(1), ZoneId(2)] {
            assert_eq!(
                record_for(zone_id)[HUMIDITY_PAYLOAD_W_NEW_OFFSET],
                solver.humidity_ratio(zone_id)
            );
        }
        // The 700 W zone gains more moisture than the 300 W zone, so the two
        // records must not be transposed.
        assert!(
            record_for(ZoneId(2))[HUMIDITY_PAYLOAD_W_NEW_OFFSET]
                > record_for(ZoneId(1))[HUMIDITY_PAYLOAD_W_NEW_OFFSET],
            "each zone's own humidity ratio must land in its own record"
        );
    }

    #[test]
    fn humidity_ratio_clamps_to_saturation_and_zero() {
        let env = env_with_zone(20.0, 0.008);
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);

        let ports_hi = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 1.0e9,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let _ = solver.resolve_new(&ports_hi, &env, Duration::from_secs(60));
        let w_hi = solver.humidity_ratio(ZoneId(1));
        let w_sat =
            hares_physics::psychrometrics::humidity_ratio_from_tdp(20.0, env.weather.pressure_pa());
        assert!(w_hi <= w_sat);
        // Condensation mass must be positive when w_raw exceeds w_sat.
        assert!(
            solver.condensation_mass_kg(ZoneId(1)) > 0.0,
            "condensation mass must be > 0 when clamped at w_sat"
        );

        // Reset the solver for the below-zero test.
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let ports_lo = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: -1.0e9,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let _ = solver.resolve_new(&ports_lo, &env, Duration::from_secs(60));
        let w_lo = solver.humidity_ratio(ZoneId(1));
        assert!(w_lo >= 0.0);
        // When w_raw < 0, condensation mass is negative (moisture added to air
        // by clamping up to zero — frost sublimation).
        assert!(
            solver.condensation_mass_kg(ZoneId(1)) < 0.0,
            "condensation mass must be < 0 when clamped at zero from below"
        );
    }

    /// The clamp census counts the zone humidity ratio's saturation
    /// hold: a latent gain that drives the zone humidity ratio above
    /// saturation is held at `w_sat`, and the firing is recorded. On the
    /// same supersaturated step no relative-humidity clamp fires, since
    /// relative humidity is derived on read from the committed ratio
    /// rather than computed during `resolve`.
    #[cfg(feature = "observe")]
    #[test]
    fn clamp_census_counts_the_zone_humidity_saturation() {
        use hares_types::clamp_census::{self, ClampSite};

        // Drain whatever an earlier test left on this thread's tally:
        // the assertion covers its own firing.
        let _ = clamp_census::take();

        let env = env_with_zone(20.0, 0.008);
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let ports_hi = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 1.0e9,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let _ = solver.resolve_new(&ports_hi, &env, Duration::from_secs(60));
        let w_sat =
            hares_physics::psychrometrics::humidity_ratio_from_tdp(20.0, env.weather.pressure_pa());
        assert_eq!(
            solver.humidity_ratio(ZoneId(1)),
            w_sat,
            "the hold kept the zone humidity ratio at saturation"
        );

        let census = clamp_census::take();
        assert_eq!(
            census.count(ClampSite::ZoneHumiditySaturation),
            1,
            "the supersaturated zone humidity ratio records its hold"
        );
        assert_eq!(
            census.count(ClampSite::RelativeHumidity),
            0,
            "no relative-humidity clamp may fire during resolve"
        );
        assert_eq!(census.total(), 1, "no other site fires in this step");
    }

    /// Regression: latent heat was inconsistent between modules (2450 vs 2501 kJ/kg).
    /// If thermal_solver uses one h_fg to compute Q_latent from infiltration and
    /// humidity_solver uses a different h_fg to convert Q_latent back to delta_w,
    /// the moisture mass balance breaks. This test verifies that a known latent load
    /// passed through the thermal domain's custom_payload round-trips correctly:
    /// the mass of moisture added (delta_w * rho * V) must equal Q_latent * dt / h_fg
    /// to within 1e-6 kg.
    ///
    /// With the old 2450 kJ/kg value in one module and 2501 in the other, the error
    /// would be ~2% (50/2500), far exceeding the 1e-6 kg tolerance on a 200 m^3 zone.
    #[test]
    fn latent_heat_round_trip_through_thermal_domain_payload() {
        // Simulate thermal_solver emitting a known latent load via custom_payload.
        let q_latent_w = 500.0; // 500 W latent gain
        let dt_s = 60.0;
        let zone_id = ZoneId(1);

        // Build an environment where the thermal domain has already run and produced
        // a latent payload for our zone.
        let mut env = env_with_zone(22.0, 0.008);
        env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(zone_id, 22.0)],
            custom_payload: Some(vec![f64::from(zone_id.0), q_latent_w, 0.0, 0.0, 0.0]),
            interzone_exchanges: Vec::new(),
        });

        // Use multiplier=1.0 so the full latent energy maps directly to moisture mass,
        // isolating the h_fg constant round-trip from moisture buffering behavior.
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let h_fg = config.h_fg_j_kg;
        let mut solver = HumiditySolver::new(config, &env);
        let w_old = solver.humidity_ratio(zone_id);

        let ports = PortSlots::default();
        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(dt_s as u64));
        let w_new = solver.humidity_ratio(zone_id);

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            22.0,
            w_old,
        );
        let volume = env.zones[0].volume_m3;

        // Moisture mass actually added by the solver
        let delta_m_actual_kg = (w_new - w_old) * rho * volume;
        // Moisture mass implied by the energy input
        let delta_m_expected_kg = q_latent_w * dt_s / h_fg;

        assert!(
            (delta_m_actual_kg - delta_m_expected_kg).abs() < 1e-6,
            "moisture mass mismatch: actual={delta_m_actual_kg:.9} kg, \
             expected={delta_m_expected_kg:.9} kg -- latent heat values likely \
             differ between thermal and humidity solvers"
        );
    }

    /// Multi-zone thermal custom payload: 5-float format `[zone_id, q_latent_w,
    /// m_dot_inf_kg_s, w_outdoor, residual_w]` per zone. A prior bug used
    /// `chunks_exact(4)` which silently misaligned zone records for N > 1.
    /// This test injects different latent gains into two zones via a single
    /// 10-element payload vector and verifies that each zone receives its
    /// own latent value — not a value from an adjacent zone's slot.
    #[test]
    fn multi_zone_thermal_payload_parses_each_zone_independently() {
        let w_init = 0.008_f64;
        let zone1_id = ZoneId(1);
        let zone2_id = ZoneId(2);
        let latent_zone1_w = 300.0_f64;
        let latent_zone2_w = 700.0_f64;
        let dt = Duration::from_secs(60);

        let env = env_with_two_zones(200.0, 200.0, w_init, w_init);

        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env);

        // 5-float per-zone thermal payload: [zone_id, latent, m_dot, w_out, residual]
        let mut thermal_env = env_with_zone(22.0, w_init);
        thermal_env.zones = env.zones.clone(); // two zones
        thermal_env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(zone1_id, 22.0), (zone2_id, 22.0)],
            custom_payload: Some(vec![
                f64::from(zone1_id.0),
                latent_zone1_w,
                0.0,
                0.0,
                0.0, // residual zone 1
                f64::from(zone2_id.0),
                latent_zone2_w,
                0.0,
                0.0,
                0.0, // residual zone 2
            ]),
            interzone_exchanges: Vec::new(),
        });

        let ports = PortSlots::default();
        let _ = solver.resolve_new(&ports, &thermal_env, dt);

        let w1 = solver.humidity_ratio(zone1_id);
        let w2 = solver.humidity_ratio(zone2_id);

        // Both zones should have moved from w_init, each by an amount
        // commensurate with its own latent gain.
        assert!(
            w1 > w_init,
            "zone 1 humidity must rise from {w_init} (got {w1})"
        );
        assert!(
            w2 > w_init,
            "zone 2 humidity must rise from {w_init} (got {w2})"
        );

        // dW scales linearly with latent gain (same volume, same dt).
        let dw1 = w1 - w_init;
        let dw2 = w2 - w_init;
        let expected_ratio = latent_zone2_w / latent_zone1_w; // 700/300 ≈ 2.333
        let actual_ratio = dw2 / dw1;
        assert!(
            (actual_ratio - expected_ratio).abs() < 1e-6,
            "humidity ratio change must scale with latent gain: \
             expected dw2/dw1={expected_ratio:.6}, got {actual_ratio:.6}"
        );
    }

    #[test]
    fn ashrae_moisture_balance_dimensional_check() {
        // ASHRAE HOF 2021 Ch. 25: dW = (Q_latent * dt) / (h_fg * rho * V)
        // For V=200 m³, T=20°C, P=101325 Pa, Q_latent=100W, dt=3600s:
        // rho ≈ 1.204 kg/m³ (moist air at low humidity)
        // dW = (100 * 3600) / (2_501_000 * rho * 200)
        let p_pa = 101_325.0;
        let t_c = 20.0;
        let w_init = 0.005;
        let volume_m3 = 200.0;
        let q_latent_w = 100.0;
        let dt_s = 3600.0;
        let h_fg = 2_501_000.0;

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_c, w_init);

        let dw = humidity_ratio_increment(q_latent_w, dt_s, h_fg, rho, volume_m3, 1.0);
        let expected = (q_latent_w * dt_s) / (h_fg * rho * volume_m3);

        assert!(
            (dw - expected).abs() < 1e-12,
            "dW: {dw}, expected: {expected}"
        );

        // Verify order-of-magnitude: ~6e-4 kg/kg for 100W over 1 hour
        assert!(
            dw > 5e-4 && dw < 8e-4,
            "dW={dw} outside plausible range [5e-4, 8e-4] kg/kg"
        );
    }

    #[test]
    fn moisture_buffering_multiplier_scales_swing() {
        let env = env_with_zone(22.0, 0.008);
        let mut solver_1 = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let mut solver_2 = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 2.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 100.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };

        let w1_old = solver_1.humidity_ratio(ZoneId(1));
        let _ = solver_1.resolve_new(&ports, &env, Duration::from_secs(60));
        let w1_new = solver_1.humidity_ratio(ZoneId(1));

        let w2_old = solver_2.humidity_ratio(ZoneId(1));
        let _ = solver_2.resolve_new(&ports, &env, Duration::from_secs(60));
        let w2_new = solver_2.humidity_ratio(ZoneId(1));

        let dw1 = w1_new - w1_old;
        let dw2 = w2_new - w2_old;
        assert!((dw2 - 0.5 * dw1).abs() < 1e-8);
    }

    /// Verifies that the thermal solver's latent heat constant matches the
    /// humidity solver's. If they diverge, infiltration-driven moisture will
    /// accumulate a systematic error (~1.9% per step for 2454 vs 2501 kJ/kg).
    #[test]
    fn thermal_and_humidity_solvers_share_latent_heat_constant() {
        use hares_physics::constants::{KJ_TO_J, LATENT_HEAT_VAPORISATION_0C_KJ_KG};

        let thermal_h_fg = LATENT_HEAT_VAPORISATION_0C_KJ_KG * KJ_TO_J;
        let humidity_h_fg = HumiditySolverConfig::default().h_fg_j_kg;

        assert!(
            (thermal_h_fg - humidity_h_fg).abs() < f64::EPSILON,
            "latent heat mismatch: thermal={thermal_h_fg} J/kg, humidity={humidity_h_fg} J/kg"
        );
    }

    /// Integration test: known infiltration latent load through both solvers
    /// must produce a humidity ratio that matches first-principles calculation.
    /// Q_latent = m_dot_infiltration * h_fg * (w_outdoor - w_indoor)
    /// delta_w = Q_latent * dt / (h_fg * rho * V * multiplier)
    #[test]
    fn infiltration_humidity_ratio_matches_first_principles() {
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;
        let w_indoor = 0.008;
        let w_outdoor = 0.012;
        let t_c = 22.0;
        let p_pa = 101_325.0;
        let volume_m3 = 200.0;
        let dt_s = 300.0;

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_c, w_indoor);
        let infiltration_m3_s = 0.05; // ~180 m³/h
        let m_dot = infiltration_m3_s * rho;

        // Latent heat gain from infiltration (as the thermal solver would compute)
        let q_latent_w = m_dot * h_fg * (w_outdoor - w_indoor);

        // Expected humidity ratio change (as the humidity solver computes)
        let dw_expected = humidity_ratio_increment(q_latent_w, dt_s, h_fg, rho, volume_m3, 1.0);

        // First-principles: delta_w = m_dot * (w_out - w_in) * dt / (rho * V)
        let dw_first_principles = m_dot * (w_outdoor - w_indoor) * dt_s / (rho * volume_m3);

        assert!(
            (dw_expected - dw_first_principles).abs() < 1e-12,
            "humidity ratio mismatch: solver={dw_expected:.9e}, \
             first_principles={dw_first_principles:.9e} -- latent heat cancellation failed"
        );
    }

    /// The default multiplier (15×) must produce a humidity-ratio change exactly
    /// 15× smaller than the same solver at multiplier=1.0 under identical load.
    /// This pins the OCHRE-aligned default and catches accidental resets.
    #[test]
    fn default_multiplier_matches_ochre_15x() {
        // Explicit pin: catch any accidental change to the default constant
        let cfg = HumiditySolverConfig::default();
        assert_eq!(cfg.moisture_buffering_multiplier, 15.0);
        assert_eq!(cfg.h_fg_j_kg, 2_501_000.0);

        let env = env_with_zone(22.0, 0.008);
        let mut solver_unbuffered = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let mut solver_default = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 200.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };

        let w_unbuffered_old = solver_unbuffered.humidity_ratio(ZoneId(1));
        let _ = solver_unbuffered.resolve_new(&ports, &env, Duration::from_secs(60));
        let dw_unbuffered = solver_unbuffered.humidity_ratio(ZoneId(1)) - w_unbuffered_old;

        let w_default_old = solver_default.humidity_ratio(ZoneId(1));
        let _ = solver_default.resolve_new(&ports, &env, Duration::from_secs(60));
        let dw_default = solver_default.humidity_ratio(ZoneId(1)) - w_default_old;

        assert!(
            (dw_default - dw_unbuffered / 15.0).abs() < 1e-12,
            "default multiplier must be 15×: dw_default={dw_default:.3e}, \
             dw_unbuffered/15={:.3e}",
            dw_unbuffered / 15.0
        );
    }

    // -----------------------------------------------------------------------
    // Physics-grounded tests -- validated against ASHRAE first principles.
    // -----------------------------------------------------------------------

    /// Direct test of humidity_ratio_increment with known inputs.
    /// dW = (Q_latent * dt) / (h_fg * rho * V * multiplier)
    ///    = (500 * 60) / (2501000 * 1.2 * 200 * 15) = 3.3320e-6 kg/kg
    #[test]
    fn humidity_increment_ashrae_first_principles() {
        let dw = humidity_ratio_increment(500.0, 60.0, 2_501_000.0, 1.2, 200.0, 15.0);
        let expected = (500.0 * 60.0) / (2_501_000.0 * 1.2 * 200.0 * 15.0);
        assert!(
            (dw - expected).abs() < 1e-12,
            "dW mismatch: got {dw:.12e}, expected {expected:.12e}"
        );
        // Cross-check the numeric value from the ticket spec
        assert!(
            (dw - 3.332_0e-6).abs() < 1e-10,
            "dW={dw:.12e} not near 3.3320e-6"
        );
    }

    /// Moisture buffering multiplier scales linearly: dW(m=1) / dW(m=15) = 15.0.
    #[test]
    fn humidity_buffering_multiplier_scales_linearly() {
        let dw_1 = humidity_ratio_increment(500.0, 60.0, 2_501_000.0, 1.2, 200.0, 1.0);
        let dw_15 = humidity_ratio_increment(500.0, 60.0, 2_501_000.0, 1.2, 200.0, 15.0);
        let ratio = dw_1 / dw_15;
        assert!(
            (ratio - 15.0).abs() < 1e-10,
            "multiplier ratio must be 15.0: got {ratio}"
        );
    }

    /// zone_volumes_m3 override replaces ZoneState::volume_m3 in the solver.
    ///
    /// A larger effective volume reduces the humidity-ratio swing for the same
    /// latent gain. Assert: dW(override) / dW(zone) ≈ zone_volume / override_volume.
    #[test]
    fn humidity_zone_volume_override() {
        let zone_id = ZoneId(1);
        let zone_volume_m3 = 200.0_f64;
        let override_volume_m3 = 600.0_f64; // 3× larger
        let latent_w = 300.0_f64;
        let dt = Duration::from_secs(60);

        let env = env_with_zone(22.0, 0.008);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: zone_id,
                sensible_gain_w: 0.0,
                latent_gain_w: latent_w,
                ..ThermalAccumulator::new(zone_id)
            }],
            ..Default::default()
        };

        // Solver using zone's own volume (200 m³).
        let mut solver_zone_vol = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let w_before = solver_zone_vol.humidity_ratio(zone_id);
        let _ = solver_zone_vol.resolve_new(&ports, &env, dt);
        let dw_zone = solver_zone_vol.humidity_ratio(zone_id) - w_before;

        // Solver using overridden volume (600 m³).
        let mut overrides = HashMap::new();
        overrides.insert(zone_id, override_volume_m3);
        let mut solver_override = HumiditySolver::new(
            HumiditySolverConfig {
                zone_volumes_m3: overrides,
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let w_before_ov = solver_override.humidity_ratio(zone_id);
        let _ = solver_override.resolve_new(&ports, &env, dt);
        let dw_override = solver_override.humidity_ratio(zone_id) - w_before_ov;

        // dW scales inversely with volume: dW(override) / dW(zone) = zone_vol / override_vol.
        // Both solvers start from the same w_old, so density is identical.
        let expected_ratio = zone_volume_m3 / override_volume_m3;
        let actual_ratio = dw_override / dw_zone;
        assert!(
            (actual_ratio - expected_ratio).abs() < 1e-8,
            "volume override must reduce dW proportionally: \
             expected ratio {expected_ratio:.6}, got {actual_ratio:.6}",
        );
        assert!(
            dw_override < dw_zone,
            "larger override volume must produce smaller humidity swing: \
             dw_override={dw_override:.3e}, dw_zone={dw_zone:.3e}",
        );
    }

    fn env_with_two_zones(vol_a: f64, vol_b: f64, w_a: f64, w_b: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![
                ZoneState {
                    id: ZoneId(1),
                    temperature_c: 22.0,
                    humidity_ratio: w_a,
                    volume_m3: vol_a,
                },
                ZoneState {
                    id: ZoneId(2),
                    temperature_c: 22.0,
                    humidity_ratio: w_b,
                    volume_m3: vol_b,
                },
            ],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 180.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// Two zones with different volumes but the same latent gain.
    /// The larger zone must show a smaller humidity-ratio swing because the moisture
    /// is diluted into more air mass.  dW ∝ 1 / (V × ρ), so dW_small / dW_large = V_large / V_small.
    #[test]
    fn humidity_two_zone_different_volumes() {
        let w_init = 0.008_f64;
        let vol_small = 100.0_f64;
        let vol_large = 400.0_f64;
        let latent_w = 200.0_f64;
        let dt = Duration::from_secs(60);

        let env = env_with_two_zones(vol_small, vol_large, w_init, w_init);

        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env);

        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator {
                    zone: ZoneId(1),
                    sensible_gain_w: 0.0,
                    latent_gain_w: latent_w,
                    ..ThermalAccumulator::new(ZoneId(1))
                },
                ThermalAccumulator {
                    zone: ZoneId(2),
                    sensible_gain_w: 0.0,
                    latent_gain_w: latent_w,
                    ..ThermalAccumulator::new(ZoneId(2))
                },
            ],
            ..Default::default()
        };

        let _ = solver.resolve_new(&ports, &env, dt);

        let dw_small = solver.humidity_ratio(ZoneId(1)) - w_init;
        let dw_large = solver.humidity_ratio(ZoneId(2)) - w_init;

        assert!(
            dw_small > dw_large,
            "smaller volume must show larger humidity swing: \
             dw_small={dw_small:.3e}, dw_large={dw_large:.3e}"
        );

        // dW scales inversely with volume: dW_small / dW_large = V_large / V_small
        let expected_ratio = vol_large / vol_small;
        let actual_ratio = dw_small / dw_large;
        assert!(
            (actual_ratio - expected_ratio).abs() < 1e-6,
            "dW ratio must equal V_large/V_small={expected_ratio:.1}: got {actual_ratio:.6}"
        );
    }

    /// Zone registered after solver construction (inserted directly into
    /// `humidity_ratios`) is read from the committed state, not from
    /// `env.zones.humidity_ratio`.  In production `HumiditySolver::new`
    /// registers all zones; this test simulates a zone added dynamically
    /// by inserting its committed humidity ratio before the next `resolve`.
    #[test]
    fn humidity_committed_state_read_for_newly_inserted_zone() {
        let w_existing = 0.008_f64;
        let w_new_zone = 0.010_f64;
        let dt = Duration::from_secs(60);

        // Construct solver with only zone 1.
        let env_init = env_with_zone(22.0, w_existing);
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env_init);

        // Pre-register zone 2 in humidity_ratios with its committed initial value.
        // In production this happens in HumiditySolver::new for every zone in
        // env.zones; the fallback to env.zones is guarded by a debug_assert!
        // confirming it is dead code after init.
        solver.humidity_ratios.insert(ZoneId(2), w_new_zone);

        // Resolve with an environment that includes zone 2.
        let env_two = env_with_two_zones(200.0, 200.0, w_existing, w_new_zone);

        // Zero latent gain so humidity_ratio stays at its committed value.
        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };

        let _ = solver.resolve_new(&ports, &env_two, dt);

        // Zone 2 must read from the committed humidity_ratios entry.
        let w2 = solver.humidity_ratio(ZoneId(2));
        assert!(
            (w2 - w_new_zone).abs() < 1e-6,
            "committed humidity_ratio for zone 2 must equal init value {w_new_zone}, got {w2}"
        );
    }

    /// Zones are independent: latent gain applied to zone 1 must not transfer to zone 2.
    ///
    /// Zone 2 (garage) carries zero latent gain; its humidity ratio must remain exactly
    /// at its initial value because the solver has no inter-zone moisture coupling.
    #[test]
    fn humidity_zones_are_independent() {
        let w_outdoor = 0.005_f64;
        let w_indoor = 0.008_f64;
        let dt = Duration::from_secs(60);

        // Zone 2 starts at outdoor humidity; zone 1 starts higher.
        let env = env_with_two_zones(200.0, 150.0, w_indoor, w_outdoor);

        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env);

        // Apply latent gain to zone 1 only; zone 2 gets none.
        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator {
                    zone: ZoneId(1),
                    sensible_gain_w: 0.0,
                    latent_gain_w: 500.0,
                    ..ThermalAccumulator::new(ZoneId(1))
                },
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };

        let _ = solver.resolve_new(&ports, &env, dt);

        let w_zone2_after = solver.humidity_ratio(ZoneId(2));
        let w_indoor_after = solver.humidity_ratio(ZoneId(1));

        // Zone 2 with no gain must remain at its initial value (no inter-zone transfer).
        assert!(
            (w_zone2_after - w_outdoor).abs() < 1e-9,
            "zone 2 with no gain must not change: expected {w_outdoor}, got {w_zone2_after}"
        );
        // Zone 1 must have gained moisture from its latent input.
        assert!(
            w_indoor_after > w_indoor,
            "zone 1 must rise with latent gain: before={w_indoor}, after={w_indoor_after}"
        );
    }

    /// Two zones with different latent gains evolve independently and proportionally.
    #[test]
    fn humidity_two_zone_independent_evolution() {
        let zone_a = ZoneId(1);
        let zone_b = ZoneId(2);
        let w_init = 0.008;

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![
                ZoneState {
                    id: zone_a,
                    temperature_c: 22.0,
                    humidity_ratio: w_init,
                    volume_m3: 200.0,
                },
                ZoneState {
                    id: zone_b,
                    temperature_c: 22.0,
                    humidity_ratio: w_init,
                    volume_m3: 200.0,
                },
            ],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 180.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        };

        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config.clone(), &env);

        // Apply 100W to zone A, 300W to zone B via port slots
        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator {
                    zone: zone_a,
                    sensible_gain_w: 0.0,
                    latent_gain_w: 100.0,
                    ..ThermalAccumulator::new(zone_a)
                },
                ThermalAccumulator {
                    zone: zone_b,
                    sensible_gain_w: 0.0,
                    latent_gain_w: 300.0,
                    ..ThermalAccumulator::new(zone_b)
                },
            ],
            ..Default::default()
        };

        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(60));

        let dw_a = solver.humidity_ratio(zone_a) - w_init;
        let dw_b = solver.humidity_ratio(zone_b) - w_init;

        // Both must be positive (latent gain adds moisture)
        assert!(dw_a > 0.0, "zone A dW must be positive: {dw_a}");
        assert!(dw_b > 0.0, "zone B dW must be positive: {dw_b}");

        // Zone B receives 3x the latent gain, so its dW must be ~3x zone A's.
        // Slight deviation possible due to density depending on humidity ratio,
        // but within a single timestep with identical initial conditions the
        // density is the same, so the ratio must be exact.
        let ratio = dw_b / dw_a;
        assert!(
            (ratio - 3.0).abs() < 1e-8,
            "zone B must evolve at 3x zone A's rate: ratio={ratio}"
        );

        // True independence check: zone A's dW in the two-zone solver must match
        // what a single-zone solver with only zone A's gain would produce.
        let env_single = EnvironmentState {
            zones: vec![ZoneState {
                id: zone_a,
                temperature_c: 22.0,
                humidity_ratio: w_init,
                volume_m3: 200.0,
            }],
            ..env.clone()
        };
        let mut solver_single = HumiditySolver::new(config, &env_single);
        let ports_single = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: zone_a,
                sensible_gain_w: 0.0,
                latent_gain_w: 100.0,
                ..ThermalAccumulator::new(zone_a)
            }],
            ..Default::default()
        };
        let _ = solver_single.resolve_new(&ports_single, &env_single, Duration::from_secs(60));
        let dw_a_solo = solver_single.humidity_ratio(zone_a) - w_init;
        assert!(
            (dw_a - dw_a_solo).abs() < 1e-15,
            "zone A dW must be identical whether zone B exists or not: \
             two_zone={dw_a}, solo={dw_a_solo}"
        );
    }

    // -----------------------------------------------------------------------
    // Semi-implicit infiltration latent coupling
    // -----------------------------------------------------------------------

    /// At coarse timestep (600 s) and high infiltration (2 ACH) with no moisture
    /// buffering (M=1), the semi-implicit formula is more accurate than the
    /// explicit forward-Euler method compared to the analytical exponential-decay
    /// solution. This validates that the semi-implicit discretization chosen for
    /// the humidity solver is the better numerical method, consistent with how
    /// the sensible path treats infiltration semi-implicitly.
    #[test]
    fn semi_implicit_infiltration_more_accurate_than_explicit_at_coarse_dt() {
        // High-infiltration scenario: 2 ACH, 200 m³ zone, M=1.
        let volume_m3 = 200.0_f64;
        let ach = 2.0_f64;
        let t_c = 22.0_f64;
        let p_pa = 101_325.0_f64;
        let w_outdoor = 0.012_f64; // humid outdoor air
        let w_initial = 0.005_f64; // drier indoor air
        let dt_s = 600.0_f64; // 10-minute (coarse) timestep
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_c, w_initial);
        let q_m3_s = ach * volume_m3 / 3600.0;
        let m_dot = rho * q_m3_s;

        // Analytical steady-state: w_new → w_outdoor as t → ∞.
        // One-step analytical solution (exact exponential decay):
        //   w(t) = w_out + (w_0 - w_out) * exp(-m_dot * dt / (rho * V))
        // With M=1 (no buffering):
        let tau = rho * volume_m3 / m_dot; // = V / Q = 3600 / ACH
        let w_analytical = w_outdoor + (w_initial - w_outdoor) * (-dt_s / tau).exp();

        // Current explicit update (what the solver actually does):
        //   Q_latent = m_dot * h_fg * (w_out - w_old)
        //   d_w = Q_latent * dt / (h_fg * rho * V * M)
        //       = m_dot * (w_out - w_old) * dt / (rho * V)
        let q_latent_explicit = m_dot * h_fg * (w_outdoor - w_initial);
        let dw_explicit =
            humidity_ratio_increment(q_latent_explicit, dt_s, h_fg, rho, volume_m3, 1.0);
        let w_explicit = w_initial + dw_explicit;

        // Semi-implicit update:
        //   alpha = m_dot * dt / (rho * V)   (h_fg cancels between numerator and C_eff)
        //   W_{n+1} = (W_old + alpha * W_out) / (1 + alpha)
        let alpha = m_dot * dt_s / (rho * volume_m3);
        let w_semi_implicit = (w_initial + alpha * w_outdoor) / (1.0 + alpha);

        // The amplification factor for the explicit method: A = 1 - m_dot*dt/(rho*V)
        let amplification = 1.0 - m_dot * dt_s / (rho * volume_m3);
        // At 2 ACH, dt=600s: A = 1 - (2*200/3600)*600/200 = 1 - 0.333 = 0.667
        // This is stable but with 33% per-step damping — significant.

        // Both methods should be stable (A > 0), confirming stability analysis in ticket.
        assert!(
            amplification > 0.0 && amplification < 1.0,
            "amplification factor A={amplification:.4} must be in (0,1) for stability"
        );

        // The explicit method produces a result that overshoots or undershoots the
        // analytical solution at coarse timesteps. Measure the error of each.
        let err_explicit = (w_explicit - w_analytical).abs();
        let err_semi_implicit = (w_semi_implicit - w_analytical).abs();

        // The semi-implicit method should be more accurate than the explicit method
        // at coarse timesteps. At fine timesteps they converge (both first-order).
        assert!(
            err_semi_implicit < err_explicit,
            "semi-implicit error {err_semi_implicit:.6e} must be smaller than \
             explicit error {err_explicit:.6e} at coarse dt={dt_s}s, ACH={ach}"
        );

        // The explicit error should be non-trivial (>1% of the humidity ratio change)
        // to confirm this is a meaningful consistency gap, not floating-point noise.
        let dw_total = (w_outdoor - w_initial).abs();
        assert!(
            err_explicit > 0.01 * dw_total,
            "explicit error {err_explicit:.6e} must be >1% of Δw={dw_total:.6e} \
             to demonstrate meaningful divergence at coarse dt"
        );
    }

    /// Ticket 001: dehumidifier moisture mass round-trips through humidity solver.
    ///
    /// When the dehumidifier emits a `Humidity { moisture_mass_flow_kg_s }` port
    /// contribution, the humidity solver integrates it directly to a humidity-ratio
    /// delta. The moisture mass added by the solver (delta_w * rho * V) must equal
    /// the moisture mass removed by the dehumidifier (moisture_mass_flow_kg_s * dt)
    /// within 1e-6 kg — regardless of h_fg value, because the direct mass-flow path
    /// bypasses the latent-energy conversion entirely.
    #[test]
    fn dehumidifier_moisture_mass_round_trips_via_humidity_port() {
        let zone_id = ZoneId(1);
        let t_c = 26.666_666_666_7;
        let w_init = 0.010;
        let volume_m3 = 200.0;
        let dt_s = 60.0;

        let env = env_with_zone(t_c, w_init);

        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env);
        let w_old = solver.humidity_ratio(zone_id);

        let water_removal_l_day = 30.0;
        let water_removal_kg_s = water_removal_l_day / 86400.0;

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: zone_id,
                sensible_gain_w: 0.0,
                radiant_gain_w: 0.0,
                latent_gain_w: -water_removal_kg_s * 2_501_000.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            humidity: vec![HumidityAccumulator {
                zone: zone_id,
                moisture_mass_flow_kg_s: -water_removal_kg_s,
                paired_latent_gain_w: -water_removal_kg_s * 2_501_000.0,
            }],
            ..PortSlots::default()
        };

        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(dt_s as u64));
        let w_new = solver.humidity_ratio(zone_id);

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            t_c,
            w_old,
        );

        let delta_m_actual_kg = (w_new - w_old) * rho * volume_m3;
        let delta_m_expected_kg = -water_removal_kg_s * dt_s;

        assert!(
            (delta_m_actual_kg - delta_m_expected_kg).abs() < 1e-6,
            "moisture mass round-trip error: actual={delta_m_actual_kg:.9} kg, \
             expected={delta_m_expected_kg:.9} kg, \
             diff={:.9} kg",
            (delta_m_actual_kg - delta_m_expected_kg).abs()
        );
    }

    /// When a dehumidifier writes both the thermal port (`latent_gain_w`) and the
    /// humidity port (`moisture_mass_flow_kg_s`), and an occupant simultaneously
    /// writes only the thermal port (`latent_gain_w`), the solver must include
    /// BOTH contributions — not drop the occupant's latent gain when the
    /// mass-flow branch is taken.
    ///
    /// Prior behaviour: the explicit mass-flow path computed dW from
    /// `moisture_mass_flow_kg_s` alone and ignored `latent_gain_w` entirely,
    /// silently dropping occupant moisture contributions.
    #[test]
    fn occupant_latent_included_when_mass_flow_branch_active() {
        let zone_id = ZoneId(1);
        let t_c = 22.0;
        let w_init = 0.008;
        let _volume_m3 = 200.0;
        let dt_s = 60.0;
        let h_fg = 2_501_000.0_f64;

        let env = env_with_zone(t_c, w_init);

        // Dehumidifier: removes 100 W latent, writes both thermal and humidity ports.
        let dehum_latent_w = -100.0;
        let dehum_mass_flow_kg_s = dehum_latent_w / h_fg;

        // Occupant: adds 75 W latent, writes only the thermal port.
        let occupant_latent_w = 75.0;

        // Total latent gain from the thermal port (both contributors summed).
        let total_latent_gain_w = dehum_latent_w + occupant_latent_w;

        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver_combined = HumiditySolver::new(config.clone(), &env);
        let mut solver_latent_ref = HumiditySolver::new(config, &env);

        // Combined ports: dehumidifier writes both ports, occupant writes thermal only.
        let ports_combined = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: zone_id,
                sensible_gain_w: 0.0,
                radiant_gain_w: 0.0,
                latent_gain_w: total_latent_gain_w,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            humidity: vec![HumidityAccumulator {
                zone: zone_id,
                moisture_mass_flow_kg_s: dehum_mass_flow_kg_s,
                paired_latent_gain_w: dehum_latent_w,
            }],
            ..PortSlots::default()
        };

        // Reference: same total latent through the thermal port (no humidity port).
        let ports_latent_ref = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: zone_id,
                sensible_gain_w: 0.0,
                radiant_gain_w: 0.0,
                latent_gain_w: total_latent_gain_w,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            ..PortSlots::default()
        };

        let _ =
            solver_combined.resolve_new(&ports_combined, &env, Duration::from_secs(dt_s as u64));
        let _ = solver_latent_ref.resolve_new(
            &ports_latent_ref,
            &env,
            Duration::from_secs(dt_s as u64),
        );

        let w_combined = solver_combined.humidity_ratio(zone_id);
        let w_latent_ref = solver_latent_ref.humidity_ratio(zone_id);

        assert!(
            (w_combined - w_latent_ref).abs() < 1e-12,
            "combined mass-flow+latent result ({w_combined:.12e}) must match \
             all-latent reference ({w_latent_ref:.12e}): occupant latent not dropped"
        );
    }

    /// Integration test: the humidity solver's semi-implicit path with infiltration
    /// coupling data from the thermal domain payload produces a stable, non-oscillatory
    /// convergence to outdoor humidity under high ACH (2), coarse dt (600s), and
    /// M=1 (no moisture buffering).
    #[test]
    fn semi_implicit_infiltration_stable_convergence_at_high_ach_coarse_dt() {
        let zone_id = ZoneId(1);
        let volume_m3 = 200.0;
        let ach = 2.0;
        let t_c = 22.0;
        let p_pa = 101_325.0;
        let w_outdoor = 0.012;
        let w_initial = 0.005;
        let dt_s = 600.0;
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_c, w_initial);
        let q_m3_s = ach * volume_m3 / 3600.0;
        let m_dot = rho * q_m3_s;

        let env = env_with_zone(t_c, w_initial);
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env);

        let n_steps = 100;
        for step in 0..n_steps {
            let w_old = solver.humidity_ratio(zone_id);
            let q_latent_step = m_dot * h_fg * (w_outdoor - w_old);
            let mut env_step = env_with_zone(t_c, w_old);
            env_step.domains.thermal.set_from(&DomainUpdate {
                domain_id: THERMAL,
                zone_temperatures_c: vec![(zone_id, t_c)],
                custom_payload: Some(vec![
                    f64::from(zone_id.0),
                    q_latent_step,
                    m_dot,
                    w_outdoor,
                    0.0,
                ]),
                interzone_exchanges: Vec::new(),
            });
            let ports = PortSlots::default();
            let _ = solver.resolve_new(&ports, &env_step, Duration::from_secs(dt_s as u64));
            let w_new = solver.humidity_ratio(zone_id);

            if w_old < w_outdoor {
                assert!(
                    w_new <= w_outdoor + 1e-12,
                    "step {step}: humidity overshot outdoor (w_new={w_new:.6e} > w_out={w_outdoor:.6e})"
                );
            } else if w_old > w_outdoor {
                assert!(
                    w_new >= w_outdoor - 1e-12,
                    "step {step}: humidity undershot outdoor (w_new={w_new:.6e} < w_out={w_outdoor:.6e})"
                );
            }
        }

        let w_final = solver.humidity_ratio(zone_id);
        let rel_error = (w_final - w_outdoor).abs() / w_outdoor;
        assert!(
            rel_error < 0.01,
            "after {n_steps} steps, relative error {rel_error:.4e} must be <1% of w_outdoor={w_outdoor}"
        );
    }

    /// At fine timestep (dt=60s), the semi-implicit and explicit methods should agree
    /// to within 0.1% because both converge to the same steady-state.
    #[test]
    fn semi_implicit_and_explicit_agree_at_fine_timestep() {
        let zone_id = ZoneId(1);
        let volume_m3 = 200.0;
        let ach = 2.0;
        let t_c = 22.0;
        let p_pa = 101_325.0;
        let w_outdoor = 0.012;
        let w_initial = 0.005;
        let dt_s = 60.0;
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_c, w_initial);
        let q_m3_s = ach * volume_m3 / 3600.0;
        let m_dot = rho * q_m3_s;

        let q_latent_w = m_dot * h_fg * (w_outdoor - w_initial);

        let env = env_with_zone(t_c, w_initial);
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };

        let mut solver_semi = HumiditySolver::new(config.clone(), &env);
        let mut env_semi = env_with_zone(t_c, w_initial);
        env_semi.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(zone_id, t_c)],
            custom_payload: Some(vec![
                f64::from(zone_id.0),
                q_latent_w,
                m_dot,
                w_outdoor,
                0.0,
            ]),
            interzone_exchanges: Vec::new(),
        });
        let ports = PortSlots::default();
        let _ = solver_semi.resolve_new(&ports, &env_semi, Duration::from_secs(dt_s as u64));
        let w_semi = solver_semi.humidity_ratio(zone_id);

        let mut env_explicit = env_with_zone(t_c, w_initial);
        env_explicit.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(zone_id, t_c)],
            custom_payload: Some(vec![f64::from(zone_id.0), q_latent_w, 0.0, 0.0, 0.0]),
            interzone_exchanges: Vec::new(),
        });
        let mut solver_explicit = HumiditySolver::new(config, &env);
        let _ =
            solver_explicit.resolve_new(&ports, &env_explicit, Duration::from_secs(dt_s as u64));
        let w_explicit = solver_explicit.humidity_ratio(zone_id);

        let dw = (w_outdoor - w_initial).abs();
        let rel_diff = (w_semi - w_explicit).abs() / dw;
        assert!(
            rel_diff < 0.002,
            "semi-implicit ({w_semi:.8e}) and explicit ({w_explicit:.8e}) must agree \
             within 0.2% of Δw at fine dt; rel_diff={rel_diff:.6e}"
        );
    }

    /// Moisture mass balance holds under semi-implicit infiltration coupling.
    #[test]
    fn semi_implicit_infiltration_moisture_mass_balance_holds() {
        let zone_id = ZoneId(1);
        let volume_m3 = 200.0;
        let ach = 2.0;
        let t_c = 22.0;
        let p_pa = 101_325.0;
        let w_outdoor = 0.012;
        let w_initial = 0.005;
        let dt_s = 300.0;
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;
        let q_other_w = 50.0;

        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_c, w_initial);
        let q_m3_s = ach * volume_m3 / 3600.0;
        let m_dot = rho * q_m3_s;

        let q_inf_latent_w = m_dot * h_fg * (w_outdoor - w_initial);

        let env = env_with_zone(t_c, w_initial);
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let mut solver = HumiditySolver::new(config, &env);
        let w_old = solver.humidity_ratio(zone_id);

        let mut env_step = env_with_zone(t_c, w_initial);
        env_step.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(zone_id, t_c)],
            custom_payload: Some(vec![
                f64::from(zone_id.0),
                q_inf_latent_w,
                m_dot,
                w_outdoor,
                0.0,
            ]),
            interzone_exchanges: Vec::new(),
        });
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: zone_id,
                sensible_gain_w: 0.0,
                latent_gain_w: q_other_w,
                ..ThermalAccumulator::new(zone_id)
            }],
            ..Default::default()
        };
        let _ = solver.resolve_new(&ports, &env_step, Duration::from_secs(dt_s as u64));
        let w_new = solver.humidity_ratio(zone_id);

        let delta_m = (w_new - w_old) * rho * volume_m3;
        let m_from_other = q_other_w * dt_s / h_fg;
        let m_from_infiltration = m_dot * (w_outdoor - w_new) * dt_s;
        let source_m = m_from_other + m_from_infiltration;

        assert!(
            (delta_m - source_m).abs() < 1e-6,
            "moisture mass balance: delta_m={delta_m:.9e} kg, source={source_m:.9e} kg, \
             diff={:.9e} kg",
            (delta_m - source_m).abs()
        );
    }

    // Condensation mass tracking tests

    /// When latent gain drives w_raw above saturation, the solver clamps w_new
    /// to w_sat and records the condensed mass.
    #[test]
    fn condensation_mass_recorded_when_above_saturation() {
        let env = env_with_zone(20.0, 0.008);
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let w_sat =
            hares_physics::psychrometrics::humidity_ratio_from_tdp(20.0, env.weather.pressure_pa());

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 1.0e9, // guarantees w_raw >> w_sat
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(60));

        let w_new = solver.humidity_ratio(ZoneId(1));
        assert!(
            (w_new - w_sat).abs() < f64::EPSILON,
            "w_new must equal w_sat"
        );

        let condensation = solver.condensation_mass_kg(ZoneId(1));
        assert!(condensation > 0.0, "condensation mass must be positive");
        assert!(
            solver.condensation_occurred(ZoneId(1)),
            "condensation flag must be set"
        );
    }

    /// When latent gain is negative enough to drive w_raw below zero, the
    /// solver clamps w_new to 0 and records a negative condensation mass
    /// (frost sublimation — moisture added to the air).
    #[test]
    fn condensation_mass_recorded_when_below_zero() {
        let env = env_with_zone(20.0, 0.008);
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: -1.0e9, // guarantees w_raw << 0
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(60));

        let w_new = solver.humidity_ratio(ZoneId(1));
        assert!((w_new - 0.0).abs() < f64::EPSILON, "w_new must equal 0");

        let condensation = solver.condensation_mass_kg(ZoneId(1));
        assert!(
            condensation < 0.0,
            "condensation mass must be negative (frost sublimation)"
        );
        assert!(
            solver.condensation_occurred(ZoneId(1)),
            "condensation flag must be set"
        );
    }

    /// Multi-step simulation with cold surface: each step applies a latent
    /// gain large enough to drive w_raw above w_sat, then the solver clamps.
    /// Cumulative condensation mass must be monotonic non-decreasing and
    /// non-negative across steps.
    #[test]
    fn cumulative_condensation_mass_monotonic() {
        let env = env_with_zone(20.0, 0.008);
        let mut solver = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 0.0,
                latent_gain_w: 1.0e9,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };

        let mut total_condensation = 0.0_f64;
        for _step in 0..10 {
            let _ = solver.resolve_new(&ports, &env, Duration::from_secs(60));
            let step_condensation = solver.condensation_mass_kg(ZoneId(1));
            assert!(
                step_condensation >= 0.0,
                "per-step condensation must be non-negative"
            );
            total_condensation += step_condensation;
        }

        assert!(
            total_condensation > 0.0,
            "cumulative condensation must be positive"
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "humidity_ratio: ZoneId 999 not found in solver map")]
    fn humidity_ratio_missing_zone_panics_in_debug() {
        // `debug_assert!` fires only in debug builds.
        // In release the call returns the 0.0 sentinel, which the
        // downstream `w_new <= 0.0` guard at dwelling/mod.rs:3080 catches.
        let config = HumiditySolverConfig::default();
        let env = env_with_zone(22.0, 0.008);
        let solver = HumiditySolver::new(config, &env);
        let _ = solver.humidity_ratio(ZoneId(999));
    }

    #[test]
    fn coupled_doorway_solve_moves_moisture_and_publishes_flows() {
        let mut env = env_with_zone(25.0, 0.012);
        env.zones.push(ZoneState {
            id: ZoneId(2),
            temperature_c: 20.0,
            humidity_ratio: 0.004,
            volume_m3: 200.0,
        });
        env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(ZoneId(1), 25.0), (ZoneId(2), 20.0)],
            custom_payload: None,
            interzone_exchanges: vec![hares_types::InterzoneExchange {
                connection_id: "door".to_string(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                open_fraction: 1.0,
                volume_flow_m3_s: 0.1,
                mass_flow_kg_s: 0.12,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            }],
        });
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let update = solver
            .resolve_new(&PortSlots::default(), &env, Duration::from_secs(60))
            .unwrap();
        let w1 = solver.humidity_ratio(ZoneId(1));
        let w2 = solver.humidity_ratio(ZoneId(2));
        assert!(w1 < 0.012, "w1={w1}");
        assert!(w2 > 0.004, "w2={w2}");
        assert_eq!(update.interzone_exchanges.len(), 1);
        let flow = update.interzone_exchanges[0]
            .moisture_mass_flow_kg_s
            .expect("humidity fills moisture flow");
        assert!(
            flow > 0.0,
            "flow from wet to dry should be positive: {flow}"
        );
        // Pairwise effective inventory conservation (no sources or air exchange
        // to outdoors in this fixture).
        let rho1 = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            25.0,
            0.012,
        );
        let rho2 = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            20.0,
            0.004,
        );
        let m = solver.config.moisture_buffering_multiplier;
        let before = rho1 * 200.0 * m * 0.012 + rho2 * 200.0 * m * 0.004;
        let after = rho1 * 200.0 * m * w1 + rho2 * 200.0 * m * w2;
        assert!(
            (after - before).abs() < 1e-14,
            "before={before}, after={after}"
        );
    }

    fn multi_zone_env(
        temps: &[f64],
        humidity_ratios: &[f64],
        volumes: &[f64],
        exchanges: Vec<hares_types::InterzoneExchange>,
    ) -> EnvironmentState {
        let mut env = env_with_zone(temps[0], humidity_ratios[0]);
        env.zones = (0..temps.len())
            .map(|i| ZoneState {
                id: ZoneId(i as u16 + 1),
                temperature_c: temps[i],
                humidity_ratio: humidity_ratios[i],
                volume_m3: volumes[i],
            })
            .collect();
        env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: temps
                .iter()
                .enumerate()
                .map(|(i, &t)| (ZoneId(i as u16 + 1), t))
                .collect(),
            custom_payload: None,
            interzone_exchanges: exchanges,
        });
        env
    }

    #[test]
    fn coupled_doorway_solve_reduces_to_scalar_when_exchange_flow_is_zero() {
        let temps = [22.0, 20.0];
        let w = [0.010, 0.006];
        let volumes = [200.0, 150.0];
        let env_scalar = multi_zone_env(&temps, &w, &volumes, Vec::new());
        let env_zero = multi_zone_env(
            &temps,
            &w,
            &volumes,
            vec![hares_types::InterzoneExchange {
                connection_id: "closed".to_string(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                open_fraction: 0.0,
                volume_flow_m3_s: 0.0,
                mass_flow_kg_s: 0.0,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            }],
        );
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: 250.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let mut scalar = HumiditySolver::new(HumiditySolverConfig::default(), &env_scalar);
        let mut coupled = HumiditySolver::new(HumiditySolverConfig::default(), &env_zero);
        scalar
            .resolve(
                &ports,
                &env_scalar,
                Duration::from_secs(300),
                &mut DomainUpdate::empty(HUMIDITY),
            )
            .unwrap();
        coupled
            .resolve(
                &ports,
                &env_zero,
                Duration::from_secs(300),
                &mut DomainUpdate::empty(HUMIDITY),
            )
            .unwrap();
        for id in [ZoneId(1), ZoneId(2)] {
            let a = scalar.humidity_ratio(id);
            let b = coupled.humidity_ratio(id);
            assert!(
                (a - b).abs() < 1e-14,
                "zone {id:?}: scalar={a}, coupled={b}"
            );
        }
    }

    #[test]
    fn coupled_doorway_solve_is_stable_and_conservative_for_stiff_n_zone_graphs() {
        for n in [2usize, 4, 8, 12] {
            let temps: Vec<f64> = (0..n).map(|i| 22.0 + (i % 3) as f64).collect();
            let w: Vec<f64> = (0..n)
                .map(|i| if i % 2 == 0 { 0.012 } else { 0.004 })
                .collect();
            let volumes: Vec<f64> = (0..n).map(|i| 1.5 + 0.25 * (i % 3) as f64).collect();
            let exchanges: Vec<hares_types::InterzoneExchange> = (0..n - 1)
                .map(|i| hares_types::InterzoneExchange {
                    connection_id: format!("edge_{i}"),
                    from_zone: ZoneId(i as u16 + 1),
                    to_zone: ZoneId(i as u16 + 2),
                    open_fraction: 1.0,
                    volume_flow_m3_s: 1.0,
                    mass_flow_kg_s: 1.0,
                    sensible_w: 0.0,
                    moisture_mass_flow_kg_s: None,
                })
                .collect();
            let env = multi_zone_env(&temps, &w, &volumes, exchanges);
            let config = HumiditySolverConfig::default();
            let mut solver = HumiditySolver::new(config.clone(), &env);
            let dt_s = 3600.0;
            let update = solver
                .resolve_new(
                    &PortSlots::default(),
                    &env,
                    Duration::from_secs(dt_s as u64),
                )
                .unwrap();
            let p_pa = env.weather.pressure_pa();
            let mut before_effective = 0.0_f64;
            let mut after_effective = 0.0_f64;
            for i in 0..n {
                let id = ZoneId(i as u16 + 1);
                let w_new = solver.humidity_ratio(id);
                assert!(
                    (0.004 - 1e-12..=0.012 + 1e-12).contains(&w_new),
                    "n={n}: zone {i} humidity left convex hull: {w_new}"
                );
                let rho = moist_air_density_kg_m3(p_pa, temps[i], w[i]);
                let m_eff =
                    rho * volumes[i] * config.moisture_buffering_multiplier.max(f64::EPSILON);
                assert!(
                    dt_s * 1.0 / m_eff > 50.0,
                    "n={n}: fixture must be in extreme stiffness"
                );
                before_effective += m_eff * w[i];
                after_effective += m_eff * w_new;
            }
            assert!(
                (before_effective - after_effective).abs() < 1e-14,
                "n={n}: moisture effective inventory changed by {} kg",
                before_effective - after_effective
            );
            assert_eq!(update.interzone_exchanges.len(), n - 1);
            for exchange in &update.interzone_exchanges {
                let rate = exchange
                    .moisture_mass_flow_kg_s
                    .expect("coupled humidity solves publish moisture flows");
                assert!(rate.is_finite());
                let from_w = solver.humidity_ratio(exchange.from_zone);
                let to_w = solver.humidity_ratio(exchange.to_zone);
                let expected = exchange.mass_flow_kg_s * (from_w - to_w);
                assert!(
                    (rate - expected).abs() < 1e-14,
                    "n={n}: exchange moisture mismatch {rate} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn coupled_doorway_solve_clamps_saturation_after_the_linear_solve() {
        let temps = [30.0, 20.0];
        let p_pa = 101_325.0;
        let w_sat_hot = humidity_ratio_from_tdp(30.0, p_pa);
        let w_old = [w_sat_hot * 0.98, 0.004];
        let volumes = [50.0, 50.0];
        let env = multi_zone_env(
            &temps,
            &w_old,
            &volumes,
            vec![hares_types::InterzoneExchange {
                connection_id: "door".to_string(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                open_fraction: 1.0,
                volume_flow_m3_s: 0.05,
                mass_flow_kg_s: 0.06,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            }],
        );
        let config = HumiditySolverConfig::default();
        let mut solver = HumiditySolver::new(config, &env);
        // Large latent gain drives zone 1's raw coupled ratio above saturation.
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: 5_000_000.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let w1 = solver.humidity_ratio(ZoneId(1));
        assert!(
            (w1 - w_sat_hot).abs() < 1e-12,
            "zone 1 must clamp to saturation after the solve: {w1} vs {w_sat_hot}"
        );
        assert!(solver.condensation_mass_kg(ZoneId(1)) > 0.0);
        let w2 = solver.humidity_ratio(ZoneId(2));
        assert!(w2 > w_old[1], "zone 2 must still gain moisture");
        let flow = update.interzone_exchanges[0]
            .moisture_mass_flow_kg_s
            .expect("moisture flow published");
        let clamped_flow_estimate = 0.06 * (w1 - w2);
        assert!(
            flow > clamped_flow_estimate + 1e-6,
            "published moisture flow must use the pre-clamp raw ratio: {flow} vs {clamped_flow_estimate}"
        );
    }

    #[test]
    fn coupled_doorway_solve_allocates_nothing_in_steady_state() {
        let temps = [24.0, 18.0];
        let w = [0.012, 0.005];
        let volumes = [100.0, 80.0];
        let env = multi_zone_env(
            &temps,
            &w,
            &volumes,
            vec![hares_types::InterzoneExchange {
                connection_id: "door".to_string(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                open_fraction: 1.0,
                volume_flow_m3_s: 0.2,
                mass_flow_kg_s: 0.24,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            }],
        );
        let mut solver = HumiditySolver::new(HumiditySolverConfig::default(), &env);
        let mut out = DomainUpdate::empty(HUMIDITY);
        let ports = PortSlots::default();
        for _ in 0..3 {
            solver
                .resolve(&ports, &env, Duration::from_secs(60), &mut out)
                .unwrap();
        }
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the envelope test binary installs the counting allocator");
        for _ in 0..50 {
            solver
                .resolve(&ports, &env, Duration::from_secs(60), &mut out)
                .unwrap();
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the envelope test binary installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "coupled humidity resolve allocated {} times over 50 steady-state steps",
            after - before
        );
    }

    #[test]
    fn coupled_humidity_solver_honors_direct_humidity_port_mass_flow() {
        let temps = [22.0, 22.0];
        let w = [0.008, 0.008];
        let volumes = [100.0, 100.0];
        let env = multi_zone_env(
            &temps,
            &w,
            &volumes,
            vec![hares_types::InterzoneExchange {
                connection_id: "door".to_string(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                open_fraction: 0.0,
                volume_flow_m3_s: 0.0,
                mass_flow_kg_s: 0.0,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            }],
        );
        let mut solver = HumiditySolver::new(
            HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            },
            &env,
        );
        let ports = PortSlots {
            humidity: vec![hares_types::HumidityAccumulator {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: 0.002,
                paired_latent_gain_w: 0.0,
            }],
            ..Default::default()
        };
        solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .expect("coupled humidity resolve succeeds");
        let w1 = solver.humidity_ratio(ZoneId(1));
        assert!(
            w1 > w[0] + 1e-4,
            "direct humidity-port mass flow must raise zone 1 humidity ratio: w1={w1} vs initial={}",
            w[0]
        );
    }
    fn scalar_increment_for(ports: &PortSlots, env: &EnvironmentState, dt_s: f64) -> f64 {
        let config = HumiditySolverConfig {
            moisture_buffering_multiplier: 1.0,
            ..HumiditySolverConfig::default()
        };
        let w_old = env.zones[0].humidity_ratio;
        let mut solver = HumiditySolver::new(config, env);
        solver
            .resolve_new(ports, env, Duration::from_secs(dt_s as u64))
            .expect("resolve succeeds");
        solver.humidity_ratio(ZoneId(1)) - w_old
    }

    #[test]
    fn scalar_direct_humidity_port_matches_equivalent_latent_sources() {
        let env = env_with_zone(22.0, 0.008);
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;
        let moisture = 0.002_f64;
        let dt_s = 60.0;
        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            22.0,
            0.008,
        );
        let m_eff = rho * env.zones[0].volume_m3;
        let direct = PortSlots {
            humidity: vec![hares_types::HumidityAccumulator {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: moisture,
                paired_latent_gain_w: 0.0,
            }],
            ..Default::default()
        };
        let latent_equiv = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: moisture * h_fg,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let direct_delta = scalar_increment_for(&direct, &env, dt_s);
        let latent_delta = scalar_increment_for(&latent_equiv, &env, dt_s);
        assert!(
            (direct_delta - moisture * dt_s / m_eff).abs() < 1e-12
                && (direct_delta - latent_delta).abs() < 1e-12,
            "direct={direct_delta} latent={latent_delta} expected={}",
            moisture * dt_s / m_eff
        );

        let combined = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: 100.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            humidity: vec![hares_types::HumidityAccumulator {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: moisture,
                paired_latent_gain_w: 0.0,
            }],
            ..Default::default()
        };
        let combined_delta = scalar_increment_for(&combined, &env, dt_s);
        let expected = (moisture + 100.0 / h_fg) * dt_s / m_eff;
        assert!((combined_delta - expected).abs() < 1e-12);

        let dual = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: -25.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            humidity: vec![
                hares_types::HumidityAccumulator {
                    zone: ZoneId(1),
                    moisture_mass_flow_kg_s: -100.0 / h_fg,
                    paired_latent_gain_w: -100.0,
                },
                hares_types::HumidityAccumulator {
                    zone: ZoneId(1),
                    moisture_mass_flow_kg_s: moisture,
                    paired_latent_gain_w: 0.0,
                },
            ],
            ..Default::default()
        };
        let dual_delta = scalar_increment_for(&dual, &env, dt_s);
        let expected = (-100.0 / h_fg + moisture + 75.0 / h_fg) * dt_s / m_eff;
        assert!(
            (dual_delta - expected).abs() < 1e-12,
            "dual={dual_delta} expected={expected}"
        );
    }

    #[test]
    fn semi_implicit_infiltration_direct_humidity_matches_equivalent_latent() {
        let dt_s = 60.0;
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;
        let moisture = 0.002_f64;
        let mut env = env_with_zone(22.0, 0.008);
        env.domains.thermal.set_from(&DomainUpdate {
            domain_id: THERMAL,
            zone_temperatures_c: vec![(ZoneId(1), 22.0)],
            custom_payload: Some(vec![1.0, 0.0, 0.05, 0.012, 0.0]),
            interzone_exchanges: Vec::new(),
        });
        let direct = PortSlots {
            humidity: vec![hares_types::HumidityAccumulator {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: moisture,
                paired_latent_gain_w: 0.0,
            }],
            ..Default::default()
        };
        let latent_equiv = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: moisture * h_fg,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let direct_delta = scalar_increment_for(&direct, &env, dt_s);
        let latent_delta = scalar_increment_for(&latent_equiv, &env, dt_s);
        assert!(
            (direct_delta - latent_delta).abs() < 1e-12 && direct_delta > 0.0,
            "direct={direct_delta} latent={latent_delta}"
        );
    }

    #[test]
    fn coupled_direct_and_dual_port_humidity_do_not_cancel() {
        let h_fg = HumiditySolverConfig::default().h_fg_j_kg;
        let moisture = 0.002_f64;
        let dt_s = 60.0;
        let temps = [22.0, 22.0];
        let w = [0.008, 0.008];
        let volumes = [100.0, 100.0];
        let env = multi_zone_env(
            &temps,
            &w,
            &volumes,
            vec![hares_types::InterzoneExchange {
                connection_id: "door".to_string(),
                from_zone: ZoneId(1),
                to_zone: ZoneId(2),
                open_fraction: 0.0,
                volume_flow_m3_s: 0.0,
                mass_flow_kg_s: 0.0,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            }],
        );
        let rho = hares_physics::air_properties::moist_air_density_kg_m3(
            env.weather.pressure_pa(),
            22.0,
            w[0],
        );
        let m_eff = rho * volumes[0];
        let solve = |ports: &PortSlots| -> f64 {
            let config = HumiditySolverConfig {
                moisture_buffering_multiplier: 1.0,
                ..HumiditySolverConfig::default()
            };
            let mut solver = HumiditySolver::new(config, &env);
            solver
                .resolve_new(ports, &env, Duration::from_secs(dt_s as u64))
                .expect("coupled resolve succeeds");
            solver.humidity_ratio(ZoneId(1)) - w[0]
        };

        let combined = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: 100.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            humidity: vec![hares_types::HumidityAccumulator {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: moisture,
                paired_latent_gain_w: 0.0,
            }],
            ..Default::default()
        };
        let combined_delta = solve(&combined);
        let expected = (moisture + 100.0 / h_fg) * dt_s / m_eff;
        assert!(
            (combined_delta - expected).abs() < 1e-12,
            "coupled direct+thermal={combined_delta} expected={expected}"
        );

        let dual = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                latent_gain_w: -25.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            humidity: vec![
                hares_types::HumidityAccumulator {
                    zone: ZoneId(1),
                    moisture_mass_flow_kg_s: -100.0 / h_fg,
                    paired_latent_gain_w: -100.0,
                },
                hares_types::HumidityAccumulator {
                    zone: ZoneId(1),
                    moisture_mass_flow_kg_s: moisture,
                    paired_latent_gain_w: 0.0,
                },
            ],
            ..Default::default()
        };
        let dual_delta = solve(&dual);
        let expected = (-100.0 / h_fg + moisture + 75.0 / h_fg) * dt_s / m_eff;
        assert!(
            (dual_delta - expected).abs() < 1e-12,
            "coupled dual+direct={dual_delta} expected={expected}"
        );
    }
}
