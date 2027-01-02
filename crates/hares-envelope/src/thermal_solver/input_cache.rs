//! Bitwise input caches for the thermal solver's per-step input build.
//!
//! Two input families are recomputed on every `build_input_vector` call but
//! depend only on a small set of inputs: the Kusuda-Achenbach ground
//! temperatures (a function of the site's four weather parameters) and the
//! infiltration/ventilation coupling (a function of the weather, the zones,
//! the scheduled flows, natural-ventilation availability and opening control,
//! HVAC fan/interlock state, and ventilation recovery/flow settings). This
//! module holds their caches.
//!
//! Every cache compares its inputs bitwise through [`f64_cache_eq`], so
//! `-0.0` and `+0.0` never alias and a `NaN` input always misses. The
//! caches reuse their buffers in place: a refresh or store allocates
//! nothing after the first call.

#[cfg(test)]
use std::collections::HashMap;

use hares_physics::ground::kusuda_achenbach_temp;
use hares_types::{EnvironmentState, SurfaceIrradiance, ZoneId};

use super::config::ThermalSolverConfig;
use super::infiltration::InfiltrationCoupling;

/// Bitwise `f64` equality for cache identity: equal only when both values are
/// finite and share the same bit pattern. `-0.0` and `+0.0` are distinct
/// (their sign bits differ) and `NaN` never matches itself, so a cache keyed
/// through this helper never aliases a value change.
#[inline]
pub(crate) fn f64_cache_eq(a: f64, b: f64) -> bool {
    a.is_finite() && a.to_bits() == b.to_bits()
}

/// Bitwise equality of two `f64` slices: same length and every element equal
/// through [`f64_cache_eq`].
pub(crate) fn slice_bits_eq(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| f64_cache_eq(*x, *y))
}

/// Bitwise equality of two state vectors through [`f64_cache_eq`].
pub(crate) fn dvector_bits_eq(a: &nalgebra::DVector<f64>, b: &nalgebra::DVector<f64>) -> bool {
    slice_bits_eq(a.as_slice(), b.as_slice())
}

/// Bitwise equality of two surface-irradiance slices: the id matches exactly
/// and every radiative component through [`f64_cache_eq`].
pub(crate) fn irradiance_bits_eq(a: &[SurfaceIrradiance], b: &[SurfaceIrradiance]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.surface_id == y.surface_id
                && f64_cache_eq(x.direct_w_m2, y.direct_w_m2)
                && f64_cache_eq(x.diffuse_w_m2, y.diffuse_w_m2)
                && f64_cache_eq(x.reflected_w_m2, y.reflected_w_m2)
                && f64_cache_eq(x.angle_of_incidence_rad, y.angle_of_incidence_rad)
        })
}

/// Flat construction-time registry of every ground depth the solver can
/// evaluate, deduplicated by `depth_m.to_bits()`, with the per-depth
/// Kusuda-Achenbach temperature for the current weather.
///
/// [`Self::refresh`] recomputes the temperatures only when one of the four
/// weather inputs (`day_of_year`, `ground_t_mean_c`, `ground_t_amplitude_c`,
/// `ground_phase_day`) changes bitwise; every lookup then reads the cached
/// value without recomputing the transcendental model.
#[derive(Debug, Clone)]
pub(crate) struct GroundTemperatureCache {
    /// Unique depths, deduplicated by `to_bits`, in first-seen order.
    depths_m: Vec<f64>,
    /// Temperatures parallel to `depths_m` for the current weather.
    temps_c: Vec<f64>,
    /// The weather parameters the temperatures were computed for. Compared
    /// through [`f64_cache_eq`], so a bitwise change to any of them forces a
    /// recompute.
    day_of_year: f64,
    ground_t_mean_c: f64,
    ground_t_amplitude_c: f64,
    ground_phase_day: f64,
    /// Site soil thermal diffusivity [m^2/day] the temperatures are evaluated
    /// with. Construction-fixed, so it is not part of the weather identity.
    soil_diffusivity_m2_per_day: f64,
    valid: bool,
}

impl GroundTemperatureCache {
    /// Builds the registry from every depth the solver evaluates, keeping the
    /// first occurrence of each distinct bit pattern, and the site soil
    /// diffusivity every evaluation uses.
    pub(crate) fn new(
        depths: impl IntoIterator<Item = f64>,
        soil_diffusivity_m2_per_day: f64,
    ) -> Self {
        let mut depths_m: Vec<f64> = Vec::new();
        for depth_m in depths {
            if !depths_m.iter().any(|d| d.to_bits() == depth_m.to_bits()) {
                depths_m.push(depth_m);
            }
        }
        let temps_c = vec![0.0; depths_m.len()];
        Self {
            depths_m,
            temps_c,
            day_of_year: f64::NAN,
            ground_t_mean_c: f64::NAN,
            ground_t_amplitude_c: f64::NAN,
            ground_phase_day: f64::NAN,
            soil_diffusivity_m2_per_day,
            valid: false,
        }
    }

    /// Recomputes every registered depth's temperature when one of the four
    /// weather inputs changed bitwise; a no-op otherwise.
    pub(crate) fn refresh(&mut self, env: &EnvironmentState) {
        if self.valid
            && f64_cache_eq(self.day_of_year, env.weather.day_of_year)
            && f64_cache_eq(self.ground_t_mean_c, env.weather.ground_t_mean_c)
            && f64_cache_eq(self.ground_t_amplitude_c, env.weather.ground_t_amplitude_c)
            && f64_cache_eq(self.ground_phase_day, env.weather.ground_phase_day)
        {
            return;
        }
        for (depth_m, temp_c) in self.depths_m.iter().zip(self.temps_c.iter_mut()) {
            *temp_c = kusuda_achenbach_temp(
                *depth_m,
                env.weather.day_of_year,
                env.weather.ground_t_mean_c,
                env.weather.ground_t_amplitude_c,
                env.weather.ground_phase_day,
                self.soil_diffusivity_m2_per_day,
            );
        }
        self.day_of_year = env.weather.day_of_year;
        self.ground_t_mean_c = env.weather.ground_t_mean_c;
        self.ground_t_amplitude_c = env.weather.ground_t_amplitude_c;
        self.ground_phase_day = env.weather.ground_phase_day;
        self.valid = true;
    }

    /// The registered temperature at `depth_m`, matched by exact bits. Every
    /// call-site depth is registered at construction from the same immutable
    /// config and wiring, so a miss is a construction bug, not a runtime
    /// condition.
    pub(crate) fn temp_at(&self, depth_m: f64) -> f64 {
        let bits = depth_m.to_bits();
        let index = self
            .depths_m
            .iter()
            .position(|d| d.to_bits() == bits)
            .unwrap_or_else(|| {
                panic!(
                    "ground temperature depth {depth_m} m was not registered at \
                     construction; the construction-time registry must include every \
                     depth the solver evaluates"
                )
            });
        self.temps_c[index]
    }
}

/// The zone fields the airflow solve reads, snapshotted for the cache
/// identity. `ZoneState`'s other fields are not read by the solve.
#[derive(Debug, Clone, Copy)]
struct AirflowZone {
    id: ZoneId,
    temperature_c: f64,
    humidity_ratio: f64,
    volume_m3: f64,
}

/// The airflow solve's runtime-mutable inputs, captured for a cache hit test.
/// The remaining solve configuration is construction-fixed; the recovery/flow
/// setters and the natural-ventilation schedule and override are represented
/// here, and snapshot restore invalidates the cache. Every `f64` is compared
/// through [`f64_cache_eq`].
#[derive(Debug, Clone, Default)]
struct AirflowIdentity {
    pressure_pa: f64,
    outdoor_temp_c: f64,
    outdoor_humidity_ratio: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    natural_ventilation_available: Option<bool>,
    /// The schedule's selected flow, or `None` when no column is declared.
    /// The cache is only consulted when the schedule read succeeded, so a
    /// read error is a miss rather than a `None` that could alias the
    /// constants' path.
    scheduled_flow_m3_s: Option<f64>,
    /// The per-zone scheduled mechanical ventilation flows: keyed so a
    /// non-primary zone's schedule transition misses the cache.
    zone_scheduled_flows_m3_s: Vec<(ZoneId, f64)>,
    /// The per-zone constant mechanical ventilation flows (`config.ventilation.
    /// zone_flow_m3_s`), sorted by zone: keyed so a runtime per-zone fan flow
    /// update misses the cache instead of serving the previous airflow solve.
    zone_flows_m3_s: Vec<(ZoneId, f64)>,
    /// The duct-leakage-normalized fan state: `hvac_active` AND at least one
    /// duct actually leaking. The solve only reads `hvac_active` behind the
    /// same gate (`infiltration.rs`'s ASHRAE 152 duct correction), so keying
    /// on the raw fan state would spuriously miss a zero-leakage building
    /// every time the fan cycles.
    hvac_active: bool,
    /// The HVAC interlock bit the natural-ventilation solve reads: true when
    /// operable windows are closed for a space-conditioning unit. Keyed so a
    /// mid-step closure flip misses the cache and re-solves the AFN instead of
    /// serving the open-window airflow.
    close_windows_for_hvac: bool,
    /// The evaluated stateless natural-ventilation schedule fraction, or
    /// `None` when the policy declares no schedule or an override replaces
    /// the schedule. Keyed so a schedule transition misses the cache; a read
    /// error is handled by the caller as a miss, matching the
    /// forced-ventilation schedule's ordering.
    nv_schedule_fraction: Option<f64>,
    /// The runtime operable-window opening-fraction override, keyed bitwise
    /// so any override change misses the cache. Under an override the
    /// schedule key stays `None`, so schedule transitions still hit.
    nv_open_fraction_override: Option<f64>,
    balanced: bool,
    sensible_recovery_efficiency: f64,
    latent_recovery_efficiency: f64,
    ventilation_flow_m3_s: f64,
    zones: Vec<AirflowZone>,
}

impl AirflowIdentity {
    /// The identity's effective fan bit: the raw `hvac_active` narrowed by
    /// the duct-leakage presence gate, exactly the condition under which
    /// `infiltration.rs` applies the ASHRAE 152 duct correction. A fan cycle
    /// on a building with no duct leakage cannot change the solve's result,
    /// so it must not change the identity either.
    fn hvac_bit(config: &ThermalSolverConfig, hvac_active: bool) -> bool {
        hvac_active
            && (config.supply_duct_leakage_m3_s > 0.0 || config.return_duct_leakage_m3_s > 0.0)
    }

    /// True when `env`, the duct-leakage-normalized `hvac_active` and the
    /// config's ventilation settings match the captured identity bitwise.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the cache identity's complete runtime key"
    )]
    #[inline]
    fn matches(
        &self,
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        hvac_active: bool,
        scheduled_flow_m3_s: Option<f64>,
        zone_scheduled_flows_m3_s: &[(ZoneId, f64)],
        close_windows_for_hvac: bool,
        nv_schedule_fraction: Option<f64>,
        nv_open_fraction_override: Option<f64>,
    ) -> bool {
        f64_cache_eq(self.pressure_pa, env.weather.pressure_pa())
            && f64_cache_eq(self.outdoor_temp_c, env.weather.outdoor_temp_c)
            && f64_cache_eq(
                self.outdoor_humidity_ratio,
                env.weather.outdoor_humidity_ratio,
            )
            && f64_cache_eq(self.wind_speed_m_s, env.weather.wind_speed_m_s)
            && f64_cache_eq(self.wind_dir_deg, env.weather.wind_dir_deg)
            && self.natural_ventilation_available == env.unavailable_periods.natural_ventilation
            && option_f64_cache_eq(self.scheduled_flow_m3_s, scheduled_flow_m3_s)
            && (self.zone_scheduled_flows_m3_s.is_empty() && zone_scheduled_flows_m3_s.is_empty()
                || self.zone_scheduled_flows_m3_s.len() == zone_scheduled_flows_m3_s.len()
                    && self
                        .zone_scheduled_flows_m3_s
                        .iter()
                        .zip(zone_scheduled_flows_m3_s)
                        .all(|((a_zone, a_flow), (b_zone, b_flow))| {
                            a_zone == b_zone && f64_cache_eq(*a_flow, *b_flow)
                        }))
            && (self.zone_flows_m3_s.is_empty() && config.ventilation.zone_flow_m3_s.is_empty()
                || self.zone_flows_m3_s.len() == config.ventilation.zone_flow_m3_s.len()
                    && self.zone_flows_m3_s.iter().all(|(zone, flow)| {
                        config
                            .ventilation
                            .zone_flow_m3_s
                            .get(zone)
                            .is_some_and(|current| f64_cache_eq(*current, *flow))
                    }))
            && self.hvac_active == Self::hvac_bit(config, hvac_active)
            && self.close_windows_for_hvac == close_windows_for_hvac
            && option_f64_cache_eq(self.nv_schedule_fraction, nv_schedule_fraction)
            && option_f64_cache_eq(self.nv_open_fraction_override, nv_open_fraction_override)
            && self.balanced == config.ventilation.balanced
            && f64_cache_eq(
                self.sensible_recovery_efficiency,
                config.ventilation.sensible_recovery_efficiency,
            )
            && f64_cache_eq(
                self.latent_recovery_efficiency,
                config.ventilation.latent_recovery_efficiency,
            )
            && f64_cache_eq(self.ventilation_flow_m3_s, config.ventilation_flow_m3_s)
            && self.zones.len() == env.zones.len()
            && self.zones.iter().zip(&env.zones).all(|(cached, zone)| {
                cached.id == zone.id
                    && f64_cache_eq(cached.temperature_c, zone.temperature_c)
                    && f64_cache_eq(cached.humidity_ratio, zone.humidity_ratio)
                    && f64_cache_eq(cached.volume_m3, zone.volume_m3)
            })
    }

    /// Overwrites the identity in place from the current inputs. The zone
    /// snapshot reuses its allocation (`clear` + `extend`).
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the cache identity's complete runtime key"
    )]
    fn capture(
        &mut self,
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        hvac_active: bool,
        scheduled_flow_m3_s: Option<f64>,
        zone_scheduled_flows_m3_s: &[(ZoneId, f64)],
        close_windows_for_hvac: bool,
        nv_schedule_fraction: Option<f64>,
        nv_open_fraction_override: Option<f64>,
    ) {
        self.pressure_pa = env.weather.pressure_pa();
        self.outdoor_temp_c = env.weather.outdoor_temp_c;
        self.outdoor_humidity_ratio = env.weather.outdoor_humidity_ratio;
        self.wind_speed_m_s = env.weather.wind_speed_m_s;
        self.wind_dir_deg = env.weather.wind_dir_deg;
        self.natural_ventilation_available = env.unavailable_periods.natural_ventilation;
        self.scheduled_flow_m3_s = scheduled_flow_m3_s;
        if !zone_scheduled_flows_m3_s.is_empty() || !self.zone_scheduled_flows_m3_s.is_empty() {
            self.zone_scheduled_flows_m3_s.clear();
            self.zone_scheduled_flows_m3_s
                .extend_from_slice(zone_scheduled_flows_m3_s);
        }
        if !config.ventilation.zone_flow_m3_s.is_empty() || !self.zone_flows_m3_s.is_empty() {
            self.zone_flows_m3_s.clear();
            self.zone_flows_m3_s.extend(
                config
                    .ventilation
                    .zone_flow_m3_s
                    .iter()
                    .map(|(&zone, &flow)| (zone, flow)),
            );
            self.zone_flows_m3_s.sort_unstable_by_key(|(zone, _)| *zone);
        }
        self.hvac_active = Self::hvac_bit(config, hvac_active);
        self.close_windows_for_hvac = close_windows_for_hvac;
        self.nv_schedule_fraction = nv_schedule_fraction;
        self.nv_open_fraction_override = nv_open_fraction_override;
        self.balanced = config.ventilation.balanced;
        self.sensible_recovery_efficiency = config.ventilation.sensible_recovery_efficiency;
        self.latent_recovery_efficiency = config.ventilation.latent_recovery_efficiency;
        self.ventilation_flow_m3_s = config.ventilation_flow_m3_s;
        self.zones.clear();
        self.zones.extend(env.zones.iter().map(|zone| AirflowZone {
            id: zone.id,
            temperature_c: zone.temperature_c,
            humidity_ratio: zone.humidity_ratio,
            volume_m3: zone.volume_m3,
        }));
    }
}

fn option_f64_cache_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => f64_cache_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// The infiltration/ventilation solve's cached result: the per-zone
/// couplings, the per-zone latent loads, and the validated air density,
/// keyed by the bitwise identity of every input that can change after
/// construction.
///
/// A hit restores the couplings and the latent loads into the caller's
/// working buffers (the latent map is moved out and cleared by the caller
/// each build, and a failed solve clears the couplings before erroring, so
/// the cache must own its copies rather than trust the working buffers to
/// still hold the cached result).
#[derive(Debug, Clone, Default)]
pub(crate) struct AirflowCache {
    identity: AirflowIdentity,
    rho: f64,
    couplings: Vec<InfiltrationCoupling>,
    latent_by_zone: Vec<(ZoneId, f64)>,
    valid: bool,
}

impl AirflowCache {
    /// The validated air density of the cached solve. Only meaningful after a
    /// hit; the caller reads it only when [`Self::matches`] returned true.
    pub(crate) fn rho(&self) -> f64 {
        self.rho
    }

    /// The cached per-zone couplings, parallel to the solve's zones.
    pub(crate) fn couplings(&self) -> &[InfiltrationCoupling] {
        &self.couplings
    }

    /// The cached per-zone latent loads, parallel to the solve's zones.
    pub(crate) fn latent_by_zone(&self) -> &[(ZoneId, f64)] {
        &self.latent_by_zone
    }

    /// Clears the cache, forcing the next call to recompute. Called by
    /// `restore_state`: a restored solver must recompute its first airflow
    /// solve rather than trust a capture from the pre-restore run.
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }

    /// Ensures the identity and result buffers can hold the current zone and
    /// roster dimensions. Restore calls this after cloning empty vectors;
    /// roster application calls it when a fresh roster adds zone flows, so
    /// the next airflow solve stores its result without allocating.
    pub(crate) fn ensure_capacities(
        &mut self,
        zone_count: usize,
        zone_flow_count: usize,
        zone_scheduled_flow_count: usize,
    ) {
        fn reserve<T>(buf: &mut Vec<T>, capacity: usize) {
            if buf.capacity() < capacity {
                buf.reserve_exact(capacity.saturating_sub(buf.len()));
            }
        }
        reserve(
            &mut self.identity.zone_scheduled_flows_m3_s,
            zone_scheduled_flow_count,
        );
        reserve(&mut self.identity.zone_flows_m3_s, zone_flow_count);
        reserve(&mut self.identity.zones, zone_count);
        reserve(&mut self.couplings, zone_count);
        reserve(&mut self.latent_by_zone, zone_count);
    }

    /// A fresh cache pre-sized for the given dimensions: the staged airflow
    /// cache a committed ventilation roster installs without allocating.
    pub(crate) fn with_capacities(
        zone_count: usize,
        zone_flow_count: usize,
        zone_scheduled_flow_count: usize,
    ) -> Self {
        let mut cache = Self::default();
        cache.ensure_capacities(zone_count, zone_flow_count, zone_scheduled_flow_count);
        cache
    }

    /// Stages the capacity rehydration [`Self::ensure_capacities`] would
    /// perform, or `None` when the live cache already holds the capacities,
    /// so a restore commit never allocates.
    pub(crate) fn restore_replacement_if_needed(
        &self,
        zone_count: usize,
        zone_flow_count: usize,
        zone_scheduled_flow_count: usize,
    ) -> Option<Self> {
        let needs_rehydration = self.identity.zone_scheduled_flows_m3_s.capacity()
            < zone_scheduled_flow_count
            || self.identity.zone_flows_m3_s.capacity() < zone_flow_count
            || self.identity.zones.capacity() < zone_count
            || self.couplings.capacity() < zone_count
            || self.latent_by_zone.capacity() < zone_count;
        if !needs_rehydration {
            return None;
        }
        let mut replacement = self.clone();
        replacement.ensure_capacities(zone_count, zone_flow_count, zone_scheduled_flow_count);
        Some(replacement)
    }

    /// Legacy cache identity check without per-zone scheduled flows.
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the cache identity's complete runtime key"
    )]
    pub(crate) fn matches(
        &self,
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        hvac_active: bool,
        scheduled_flow_m3_s: Option<f64>,
        close_windows_for_hvac: bool,
        nv_schedule_fraction: Option<f64>,
        nv_open_fraction_override: Option<f64>,
    ) -> bool {
        self.matches_with_zone_flows(
            config,
            env,
            hvac_active,
            scheduled_flow_m3_s,
            &[],
            close_windows_for_hvac,
            nv_schedule_fraction,
            nv_open_fraction_override,
        )
    }

    /// Legacy cache store without per-zone scheduled flows.
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the cache's complete key plus its result"
    )]
    pub(crate) fn store(
        &mut self,
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        hvac_active: bool,
        scheduled_flow_m3_s: Option<f64>,
        close_windows_for_hvac: bool,
        nv_schedule_fraction: Option<f64>,
        nv_open_fraction_override: Option<f64>,
        rho: f64,
        couplings: &[InfiltrationCoupling],
        latent_by_zone: &[(ZoneId, f64)],
    ) {
        self.store_with_zone_flows(
            config,
            env,
            hvac_active,
            scheduled_flow_m3_s,
            &[],
            close_windows_for_hvac,
            nv_schedule_fraction,
            nv_open_fraction_override,
            rho,
            couplings,
            latent_by_zone,
        );
    }

    /// True when every runtime-mutable input is bitwise unchanged since the
    /// cached solve. `scheduled_flow_m3_s` is `None` for the constants' path;
    /// the caller only consults the cache when the schedule read succeeded,
    /// so a read error never reaches here as a `None`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the cache identity's complete runtime key"
    )]
    pub(crate) fn matches_with_zone_flows(
        &self,
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        hvac_active: bool,
        scheduled_flow_m3_s: Option<f64>,
        zone_scheduled_flows_m3_s: &[(ZoneId, f64)],
        close_windows_for_hvac: bool,
        nv_schedule_fraction: Option<f64>,
        nv_open_fraction_override: Option<f64>,
    ) -> bool {
        self.valid
            && self.identity.matches(
                config,
                env,
                hvac_active,
                scheduled_flow_m3_s,
                zone_scheduled_flows_m3_s,
                close_windows_for_hvac,
                nv_schedule_fraction,
                nv_open_fraction_override,
            )
    }

    /// Captures a fresh solve's inputs and outputs. Every buffer is reused in
    /// place: no allocation after the first store.
    // The argument list is exactly the cache's complete key (config, env,
    // hvac state, selected flow) plus its result (rho, couplings, latent); a
    // grouping struct would only relocate the same fields.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the cache's complete key plus its result"
    )]
    pub(crate) fn store_with_zone_flows(
        &mut self,
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        hvac_active: bool,
        scheduled_flow_m3_s: Option<f64>,
        zone_scheduled_flows_m3_s: &[(ZoneId, f64)],
        close_windows_for_hvac: bool,
        nv_schedule_fraction: Option<f64>,
        nv_open_fraction_override: Option<f64>,
        rho: f64,
        couplings: &[InfiltrationCoupling],
        latent_by_zone: &[(ZoneId, f64)],
    ) {
        self.identity.capture(
            config,
            env,
            hvac_active,
            scheduled_flow_m3_s,
            zone_scheduled_flows_m3_s,
            close_windows_for_hvac,
            nv_schedule_fraction,
            nv_open_fraction_override,
        );
        self.rho = rho;
        self.couplings.clear();
        self.couplings.extend_from_slice(couplings);
        self.latent_by_zone.clear();
        self.latent_by_zone.extend_from_slice(latent_by_zone);
        self.latent_by_zone.sort_unstable_by_key(|(zone, _)| *zone);
        self.valid = true;
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;
    use hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY;
    use hares_types::{EnvironmentState, GridState, WeatherState, ZoneState};

    use crate::thermal_solver::config::MechanicalVentilationParams;

    fn weather(day_of_year: f64) -> WeatherState {
        WeatherState {
            outdoor_temp_c: 5.0,
            outdoor_humidity_ratio: 0.004,
            wind_speed_m_s: 3.0,
            wind_dir_deg: 180.0,
            ground_temp_c: 10.0,
            sky_temp_c: 0.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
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
            ground_t_amplitude_c: 8.0,
            ground_phase_day: 35.0,
            day_of_year,
        }
    }

    fn env(day_of_year: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: Default::default(),
            zones: vec![
                ZoneState {
                    id: ZoneId(1),
                    temperature_c: 21.0,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                },
                ZoneState {
                    id: ZoneId(2),
                    temperature_c: 18.0,
                    humidity_ratio: 0.006,
                    volume_m3: 120.0,
                },
            ],
            weather: weather(day_of_year),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: Default::default(),
            domains: Default::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .unwrap(),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn direct_ground_temp(env: &EnvironmentState, depth_m: f64) -> f64 {
        direct_ground_temp_with(env, depth_m, DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY)
    }

    fn direct_ground_temp_with(
        env: &EnvironmentState,
        depth_m: f64,
        diffusivity_m2_per_day: f64,
    ) -> f64 {
        kusuda_achenbach_temp(
            depth_m,
            env.weather.day_of_year,
            env.weather.ground_t_mean_c,
            env.weather.ground_t_amplitude_c,
            env.weather.ground_phase_day,
            diffusivity_m2_per_day,
        )
    }

    #[test]
    fn f64_cache_eq_rejects_signed_zero_aliasing_and_non_finite_values() {
        assert!(f64_cache_eq(1.0, 1.0));
        assert!(f64_cache_eq(-2.5, -2.5));
        assert!(!f64_cache_eq(0.0, -0.0), "+0.0 and -0.0 must not alias");
        assert!(!f64_cache_eq(-0.0, 0.0), "-0.0 and +0.0 must not alias");
        assert!(!f64_cache_eq(f64::NAN, f64::NAN), "NaN must always miss");
        assert!(!f64_cache_eq(f64::INFINITY, f64::INFINITY));
        assert!(!f64_cache_eq(f64::NEG_INFINITY, f64::NEG_INFINITY));
    }

    #[test]
    fn slice_and_irradiance_bits_eq_reject_signed_zero() {
        assert!(slice_bits_eq(&[1.0, 2.0], &[1.0, 2.0]));
        assert!(!slice_bits_eq(&[0.0], &[-0.0]));
        assert!(!slice_bits_eq(&[1.0], &[1.0, 1.0]));

        let a = SurfaceIrradiance {
            surface_id: 1,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        };
        let mut b = a.clone();
        b.direct_w_m2 = -0.0;
        assert!(
            !irradiance_bits_eq(std::slice::from_ref(&a), std::slice::from_ref(&b)),
            "an irradiance component's signed zero must not alias"
        );
    }

    #[test]
    fn ground_cache_deduplicates_depths_by_bits() {
        let cache = GroundTemperatureCache::new(
            [2.0, 0.5, 2.0, 0.0, 0.5, -0.0],
            DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        );
        assert_eq!(cache.depths_m.len(), 4);
        assert_eq!(cache.depths_m[..3], [2.0, 0.5, 0.0]);
        assert_eq!(
            cache.depths_m[3].to_bits(),
            (-0.0_f64).to_bits(),
            "signed-zero depths have distinct bit patterns and must not deduplicate"
        );
    }

    #[test]
    fn ground_cache_matches_direct_evaluation_and_recomputes_on_each_weather_input() {
        let env = env(1.0);
        let mut cache =
            GroundTemperatureCache::new([0.0, 0.5, 2.4], DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY);
        cache.refresh(&env);
        for &depth_m in &[0.0, 0.5, 2.4] {
            assert_eq!(
                cache.temp_at(depth_m).to_bits(),
                direct_ground_temp(&env, depth_m).to_bits(),
                "depth {depth_m} must match the direct Kusuda evaluation bit for bit"
            );
        }

        // Each of the four weather inputs, changed in isolation, must force a
        // recompute that tracks the new value.
        let mut changed = env.clone();
        changed.weather.day_of_year += 10.0;
        cache.refresh(&changed);
        assert_ne!(
            cache.temp_at(0.0).to_bits(),
            direct_ground_temp(&env, 0.0).to_bits(),
            "a day_of_year change must recompute"
        );
        assert_eq!(
            cache.temp_at(0.0).to_bits(),
            direct_ground_temp(&changed, 0.0).to_bits()
        );

        cache.refresh(&env);
        let mut changed = env.clone();
        changed.weather.ground_t_mean_c += 3.0;
        cache.refresh(&changed);
        assert_eq!(
            cache.temp_at(0.0).to_bits(),
            direct_ground_temp(&changed, 0.0).to_bits(),
            "a ground_t_mean_c change must recompute"
        );

        cache.refresh(&env);
        let mut changed = env.clone();
        changed.weather.ground_t_amplitude_c += 2.0;
        cache.refresh(&changed);
        assert_eq!(
            cache.temp_at(0.0).to_bits(),
            direct_ground_temp(&changed, 0.0).to_bits(),
            "a ground_t_amplitude_c change must recompute"
        );

        cache.refresh(&env);
        let mut changed = env.clone();
        changed.weather.ground_phase_day += 5.0;
        cache.refresh(&changed);
        assert_eq!(
            cache.temp_at(0.0).to_bits(),
            direct_ground_temp(&changed, 0.0).to_bits(),
            "a ground_phase_day change must recompute"
        );
    }

    #[test]
    fn ground_cache_signed_zero_weather_input_forces_recompute() {
        let mut env = env(1.0);
        env.weather.ground_t_mean_c = 0.0;
        env.weather.ground_t_amplitude_c = 0.0;
        let mut cache = GroundTemperatureCache::new([0.0], DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY);
        cache.refresh(&env);
        let positive_zero = cache.temp_at(0.0);

        // With zero amplitude the Kusuda subtraction preserves the mean's
        // zero sign, so an erroneous hit is observable rather than vacuous.
        let mut signed = env.clone();
        signed.weather.ground_t_mean_c = -0.0;
        cache.refresh(&signed);
        assert_eq!(
            cache.temp_at(0.0).to_bits(),
            direct_ground_temp(&signed, 0.0).to_bits()
        );
        assert_ne!(cache.temp_at(0.0).to_bits(), positive_zero.to_bits());
    }

    #[test]
    fn ground_cache_nan_weather_input_forces_recompute() {
        let env = env(1.0);
        let mut cache = GroundTemperatureCache::new([0.0], DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY);
        cache.refresh(&env);
        assert!(cache.temp_at(0.0).is_finite());
        // A NaN weather parameter must never alias the cached finite weather:
        // the refresh runs and the Kusuda evaluation propagates the NaN.
        let mut nan = env.clone();
        nan.weather.ground_t_mean_c = f64::NAN;
        cache.refresh(&nan);
        assert!(
            cache.temp_at(0.0).is_nan(),
            "a NaN weather input must recompute, never hit"
        );
    }

    /// The registry evaluates every depth with the site diffusivity it was
    /// built with, so two caches over the same weather and depth disagree
    /// exactly as their diffusivities do.
    #[test]
    fn ground_cache_temperature_tracks_the_configured_soil_diffusivity() {
        let env = env(1.0);
        let mut slow = GroundTemperatureCache::new([1.0], 0.02);
        let mut fast = GroundTemperatureCache::new([1.0], 0.10);
        slow.refresh(&env);
        fast.refresh(&env);

        assert_eq!(
            slow.temp_at(1.0).to_bits(),
            direct_ground_temp_with(&env, 1.0, 0.02).to_bits(),
            "the slow cache must match the Kusuda evaluation at its own diffusivity"
        );
        assert_eq!(
            fast.temp_at(1.0).to_bits(),
            direct_ground_temp_with(&env, 1.0, 0.10).to_bits(),
            "the fast cache must match the Kusuda evaluation at its own diffusivity"
        );
        assert_ne!(
            slow.temp_at(1.0).to_bits(),
            fast.temp_at(1.0).to_bits(),
            "a diffusivity change must change the evaluated ground temperature"
        );
    }

    /// `refresh` and `temp_at` reuse their buffers, so repeated calls in
    /// steady state touch the heap zero times. The unit-test binary installs
    /// the counting allocator (`lib.rs`), so the per-thread delta is real.
    #[test]
    fn ground_cache_refresh_and_temp_at_allocate_nothing() {
        let mut env = env(1.0);
        // A non-zero amplitude makes a day-of-year move change the evaluated
        // temperature, so the bracket below exercises the recompute path as
        // well as the cache-hit path.
        env.weather.ground_t_amplitude_c = 8.0;
        let mut cache =
            GroundTemperatureCache::new([0.0, 0.5, 2.4], DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY);
        // Warm-up: establish a valid cached weather identity. `new` allocated
        // `temps_c`; the steady-state bracket below must not grow it.
        cache.refresh(&env);

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test binary installs the counting allocator");
        for step in 0..100 {
            env.weather.day_of_year = 1.0 + (step / 10) as f64;
            cache.refresh(&env);
            for depth_m in [0.0, 0.5, 2.4] {
                std::hint::black_box(cache.temp_at(depth_m));
            }
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test binary installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "100 refresh and temp_at rounds allocated {} times; the ground \
             temperature cache must reuse its buffers",
            after - before
        );
    }

    fn airflow_config() -> ThermalSolverConfig {
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.ventilation = MechanicalVentilationParams {
            balanced: true,
            sensible_recovery_efficiency: 0.7,
            latent_recovery_efficiency: 0.5,
            ..MechanicalVentilationParams::default()
        };
        config.ventilation_flow_m3_s = 0.05;
        config
    }

    #[test]
    fn airflow_identity_hits_unchanged_inputs_and_misses_each_change() {
        let env = env(1.0);
        let config = airflow_config();
        let mut cache = AirflowCache::default();
        assert!(!cache.matches(&config, &env, false, None, false, None, None));

        let mut latent = vec![(ZoneId(1), 12.0), (ZoneId(2), 4.0)];
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, None, false, None, None));
        assert_eq!(cache.rho().to_bits(), 1.2_f64.to_bits());
        assert_eq!(
            cache.latent_by_zone(),
            &[(ZoneId(1), 12.0), (ZoneId(2), 4.0)]
        );

        // Zero duct leakage: the fan state is not part of the solve's
        // identity (infiltration's duct correction never fires), so the
        // toggle must hit.
        assert!(
            cache.matches(&config, &env, true, None, false, None, None),
            "hvac toggle with no duct leakage"
        );
        let env_changes = [
            ("pressure", {
                let mut changed = env.clone();
                changed.weather.pressure_kpa += 1.0;
                changed
            }),
            ("outdoor temperature", {
                let mut changed = env.clone();
                changed.weather.outdoor_temp_c += 1.0;
                changed
            }),
            ("outdoor humidity", {
                let mut changed = env.clone();
                changed.weather.outdoor_humidity_ratio += 0.001;
                changed
            }),
            ("wind speed", {
                let mut changed = env.clone();
                changed.weather.wind_speed_m_s += 0.5;
                changed
            }),
            ("wind direction", {
                let mut changed = env.clone();
                changed.weather.wind_dir_deg += 10.0;
                changed
            }),
            ("zone id", {
                let mut changed = env.clone();
                changed.zones[0].id = ZoneId(9);
                changed
            }),
            ("zone temperature", {
                let mut changed = env.clone();
                changed.zones[0].temperature_c += 1.0;
                changed
            }),
            ("zone humidity", {
                let mut changed = env.clone();
                changed.zones[0].humidity_ratio += 0.001;
                changed
            }),
            ("zone volume", {
                let mut changed = env.clone();
                changed.zones[0].volume_m3 += 10.0;
                changed
            }),
            ("zone count", {
                let mut changed = env.clone();
                changed.zones.pop();
                changed
            }),
            ("natural ventilation availability", {
                let mut changed = env.clone();
                changed.unavailable_periods.natural_ventilation = Some(false);
                changed
            }),
        ];
        for (field, changed) in env_changes {
            assert!(
                !cache.matches(&config, &changed, false, None, false, None, None),
                "{field}"
            );
        }

        let config_changes = [
            ("balanced flag", {
                let mut changed = config.clone();
                changed.ventilation.balanced = false;
                changed
            }),
            ("sensible recovery", {
                let mut changed = config.clone();
                changed.ventilation.sensible_recovery_efficiency = 0.6;
                changed
            }),
            ("latent recovery", {
                let mut changed = config.clone();
                changed.ventilation.latent_recovery_efficiency = 0.4;
                changed
            }),
            ("ventilation flow", {
                let mut changed = config.clone();
                changed.ventilation_flow_m3_s = 0.06;
                changed
            }),
            ("per-zone ventilation flow", {
                let mut changed = config.clone();
                changed.ventilation.zone_flow_m3_s.insert(ZoneId(2), 0.045);
                changed
            }),
        ];
        for (field, changed) in config_changes {
            assert!(
                !cache.matches(&changed, &env, false, None, false, None, None),
                "{field}"
            );
        }
        assert!(
            !cache.matches(&config, &env, false, Some(0.1), false, None, None),
            "selected scheduled flow"
        );

        // Re-storing refills the latent list in place.
        latent.clear();
        latent.push((ZoneId(1), 99.0));
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.3,
            &[],
            &latent,
        );
        assert_eq!(cache.latent_by_zone(), &[(ZoneId(1), 99.0)]);
        assert!(cache.matches(&config, &env, true, None, false, None, None));
    }

    /// The cache's fan bit is the duct-leakage gate infiltration actually
    /// applies, so a fan cycle only invalidates the cache when a duct leaks.
    #[test]
    fn airflow_identity_ignores_hvac_toggle_unless_a_duct_leaks() {
        let env = env(1.0);
        let mut cache = AirflowCache::default();
        let latent: Vec<(ZoneId, f64)> = Vec::new();

        // Both leakages zero: fan cycling hits.
        let config = airflow_config();
        assert_eq!(config.supply_duct_leakage_m3_s, 0.0);
        assert_eq!(config.return_duct_leakage_m3_s, 0.0);
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(
            cache.matches(&config, &env, true, None, false, None, None),
            "a fan cycle on a zero-leakage building must hit"
        );
        cache.store(
            &config,
            &env,
            true,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(
            cache.matches(&config, &env, false, None, false, None, None),
            "capturing the active fan must normalize it too"
        );

        // Either duct leaking: the fan state is load-bearing, so the
        // toggle must miss.
        for (which, leakage) in [
            ("supply", (0.01, 0.0)),
            ("return", (0.0, 0.01)),
            ("both", (0.01, 0.01)),
        ] {
            let mut config = airflow_config();
            config.supply_duct_leakage_m3_s = leakage.0;
            config.return_duct_leakage_m3_s = leakage.1;
            cache.store(
                &config,
                &env,
                false,
                None,
                false,
                None,
                None,
                1.2,
                &[],
                &latent,
            );
            assert!(
                !cache.matches(&config, &env, true, None, false, None, None),
                "a fan cycle with {which} duct leakage must miss"
            );
            assert!(
                cache.matches(&config, &env, false, None, false, None, None),
                "the same fan state with {which} duct leakage must hit"
            );
            cache.store(
                &config,
                &env,
                true,
                None,
                false,
                None,
                None,
                1.2,
                &[],
                &latent,
            );
            assert!(
                !cache.matches(&config, &env, false, None, false, None, None),
                "stopping the fan with {which} duct leakage must miss"
            );
            assert!(
                cache.matches(&config, &env, true, None, false, None, None),
                "the same active state with {which} duct leakage must hit"
            );
        }
    }

    #[test]
    fn airflow_identity_signed_zero_and_nan_inputs_force_miss() {
        let env = env(1.0);
        let config = airflow_config();
        let mut cache = AirflowCache::default();
        let latent: Vec<(ZoneId, f64)> = Vec::new();
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );

        let mut nan = env.clone();
        nan.weather.wind_speed_m_s = f64::NAN;
        assert!(
            !cache.matches(&config, &nan, false, None, false, None, None),
            "a NaN weather input must always miss"
        );

        let mut positive = env.clone();
        positive.weather.outdoor_temp_c = 0.0;
        cache.store(
            &config,
            &positive,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        let mut signed = positive.clone();
        signed.weather.outdoor_temp_c = -0.0;
        assert!(
            !cache.matches(&config, &signed, false, None, false, None, None),
            "+0.0 and -0.0 outdoor temperature must not alias"
        );

        cache.store(
            &config,
            &env,
            false,
            Some(0.0),
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, Some(0.0), false, None, None));
        assert!(
            !cache.matches(&config, &env, false, Some(-0.0), false, None, None),
            "signed-zero scheduled flows must not alias"
        );
    }

    #[test]
    fn airflow_identity_tracks_per_zone_scheduled_flows() {
        let env = env(1.0);
        let config = airflow_config();
        let mut cache = AirflowCache::default();
        let flows = [(ZoneId(2), 0.1)];
        cache.store_with_zone_flows(
            &config,
            &env,
            false,
            None,
            &flows,
            false,
            None,
            None,
            1.2,
            &[],
            &[],
        );
        assert!(
            cache.matches_with_zone_flows(&config, &env, false, None, &flows, false, None, None,)
        );
        assert!(!cache.matches_with_zone_flows(
            &config,
            &env,
            false,
            None,
            &[(ZoneId(2), 0.2)],
            false,
            None,
            None,
        ));
        assert!(!cache.matches_with_zone_flows(
            &config,
            &env,
            false,
            None,
            &[(ZoneId(3), 0.1)],
            false,
            None,
            None,
        ));
    }

    #[test]
    fn airflow_cache_invalidate_forces_a_miss() {
        let env = env(1.0);
        let config = airflow_config();
        let mut cache = AirflowCache::default();
        cache.store(&config, &env, false, None, false, None, None, 1.2, &[], &[]);
        assert!(cache.matches(&config, &env, false, None, false, None, None));
        cache.invalidate();
        assert!(!cache.matches(&config, &env, false, None, false, None, None));
    }

    #[test]
    fn airflow_cache_round_trips_the_couplings() {
        use super::super::infiltration::apply_infiltration_and_ventilation;

        let env = env(1.0);
        let config = airflow_config();
        let mut couplings = Vec::new();
        let mut latent = Vec::new();
        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();
        assert!(!couplings.is_empty(), "the fixture must produce couplings");

        let mut cache = AirflowCache::default();
        cache.store(
            &config, &env, false, None, false, None, None, 1.2, &couplings, &latent,
        );
        assert_eq!(cache.couplings().len(), couplings.len());
        assert_eq!(cache.couplings()[0].zone, couplings[0].zone);

        // A later store with fewer couplings tracks the shorter slice.
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &couplings[..1],
            &latent,
        );
        assert_eq!(cache.couplings().len(), 1);
    }

    /// The interlock bit and the evaluated natural-ventilation schedule
    /// fraction are part of the airflow identity: flipping either misses the
    /// cache, so a closure or schedule transition never serves the open-window
    /// airflow.
    #[test]
    fn airflow_identity_misses_on_interlock_and_schedule_flips() {
        let env = env(1.0);
        let config = airflow_config();
        let mut cache = AirflowCache::default();
        let latent: Vec<(ZoneId, f64)> = Vec::new();
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, None, false, None, None));
        assert!(
            !cache.matches(&config, &env, false, None, true, None, None),
            "closing the windows for HVAC must miss"
        );
        assert!(
            !cache.matches(&config, &env, false, None, false, Some(0.5), None),
            "a schedule transition must miss"
        );

        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            Some(0.5),
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, None, false, Some(0.5), None));
        assert!(
            !cache.matches(&config, &env, false, None, false, Some(0.25), None),
            "a changed schedule fraction must miss"
        );
        assert!(
            !cache.matches(&config, &env, false, None, false, None, None),
            "clearing the schedule must miss"
        );
    }

    /// The runtime open-fraction override is part of the airflow identity:
    /// any override transition misses, signed zeros do not alias, and an
    /// override keyed with its schedule cleared hits across unchanged inputs.
    #[test]
    fn airflow_identity_keys_the_open_fraction_override() {
        let env = env(1.0);
        let config = airflow_config();
        let mut cache = AirflowCache::default();
        let latent: Vec<(ZoneId, f64)> = Vec::new();
        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            None,
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, None, false, None, None));
        assert!(
            !cache.matches(&config, &env, false, None, false, None, Some(0.8)),
            "adding an override must miss the cached no-override airflow"
        );

        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            Some(0.8),
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, None, false, None, Some(0.8)));
        assert!(
            !cache.matches(&config, &env, false, None, false, None, Some(0.4)),
            "a changed override must miss"
        );
        assert!(
            !cache.matches(&config, &env, false, None, false, None, None),
            "clearing the override must miss"
        );

        cache.store(
            &config,
            &env,
            false,
            None,
            false,
            None,
            Some(0.0),
            1.2,
            &[],
            &latent,
        );
        assert!(cache.matches(&config, &env, false, None, false, None, Some(0.0)));
        assert!(
            !cache.matches(&config, &env, false, None, false, None, Some(-0.0)),
            "signed-zero overrides must not alias"
        );
    }
}
