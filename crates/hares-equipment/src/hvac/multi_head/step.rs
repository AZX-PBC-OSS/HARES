//! Per-step control orchestration, port deposition, and telemetry publication.

use super::*;

fn ensure_staged_finite(
    owner: &str,
    context: &str,
    field: &str,
    value: f64,
) -> Result<(), HaresError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(HaresError::Equipment(format!(
            "Multi Head Mini Split '{owner}': non-finite staged {context}.{field}: {value}"
        )))
    }
}

impl MultiHeadMiniSplit {
    pub(super) fn publish_current_values_to_outputs_and_telemetry(&mut self) {
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(self.last_electric_w)),
                reactive_power_var: Some(self.last_reactive_var),
                fuel_w: None,
                thermal_output_w: self.last_thermal_output_w,
                sensible_cooling_w: self.last_sensible_cooling_w,
                latent_cooling_w: self.last_latent_cooling_w,
            },
            state: CoreState {
                operating_mode: Some(self.last_operating_mode),
                soc: None,
                speed_index: Some(self.last_speed_index),
                setpoint_c: None,
            },
            performance: CorePerformance {
                cop: self.last_cop,
                main_power_w: self.last_main_power_w,
            },
        };
        self.write_telemetry();
    }

    fn write_telemetry(&mut self) {
        let caches = &mut self.telemetry_caches;
        let electric_kw = self.last_electric_w;
        self.telemetry.set_existing_cached(
            &mut caches.electric_kw,
            hares_types::telemetry_keys::ELECTRIC_KW,
            electric_kw,
        );
        self.telemetry.set_existing_cached(
            &mut caches.reactive_power_kvar,
            hares_types::telemetry_keys::REACTIVE_POWER_KVAR,
            self.last_reactive_var,
        );
        self.telemetry.set_existing_cached(
            &mut caches.thermal_output_w,
            hares_types::telemetry_keys::THERMAL_OUTPUT_W,
            self.last_thermal_output_w.unwrap_or(0.0),
        );
        let sensible_total: f64 = self
            .heads
            .iter()
            .map(|head| (-head.last_sensible_cooling_w).max(0.0))
            .sum();
        let coil_sensible_total: f64 = self
            .heads
            .iter()
            .map(|head| head.last_coil_sensible_cooling_w)
            .sum();
        let latent_total: f64 = self
            .heads
            .iter()
            .map(|head| head.last_latent_cooling_w)
            .sum();
        self.telemetry.set_existing_cached(
            &mut caches.sensible_cooling_w,
            hares_types::telemetry_keys::SENSIBLE_COOLING_W,
            sensible_total,
        );
        self.telemetry.set_existing_cached(
            &mut caches.latent_cooling_w,
            hares_types::telemetry_keys::LATENT_COOLING_W,
            latent_total,
        );
        self.telemetry.set_existing_cached(
            &mut caches.coil_sensible_cooling_w,
            hares_types::telemetry_keys::COIL_SENSIBLE_COOLING_W,
            coil_sensible_total,
        );
        self.telemetry.set_existing_cached(
            &mut caches.coil_latent_cooling_w,
            hares_types::telemetry_keys::COIL_LATENT_COOLING_W,
            latent_total,
        );
        self.telemetry.set_existing_cached(
            &mut caches.operating_mode,
            hares_types::telemetry_keys::OPERATING_MODE,
            self.last_operating_mode.as_code(),
        );
        self.telemetry.set_existing_cached(
            &mut caches.speed_index,
            hares_types::telemetry_keys::SPEED_INDEX,
            f64::from(self.last_speed_index),
        );
        self.telemetry.set_existing_cached(
            &mut caches.defrost_active,
            hares_types::telemetry_keys::DEFROST_ACTIVE,
            if self.last_defrost_active { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut caches.cop,
            hares_types::telemetry_keys::COP,
            self.last_cop.unwrap_or(0.0),
        );
        self.telemetry.set_existing_cached(
            &mut caches.runtime_fraction,
            hares_types::telemetry_keys::RUNTIME_FRACTION,
            self.last_rtf,
        );
        self.telemetry.set_existing_cached(
            &mut caches.part_load_ratio,
            hares_types::telemetry_keys::PART_LOAD_RATIO,
            self.last_plr,
        );
        self.telemetry.set_existing_cached(
            &mut caches.part_load_factor,
            hares_types::telemetry_keys::PART_LOAD_FACTOR,
            self.last_plf,
        );
        self.telemetry.set_existing_cached(
            &mut caches.max_capacity_fraction,
            hares_types::telemetry_keys::MAX_CAPACITY_FRACTION,
            self.max_capacity_fraction,
        );
        let main_power_kw = self.last_main_power_w.unwrap_or(0.0);
        let compressor_kw =
            (main_power_kw - self.last_crankcase_w - self.last_pan_heater_w).max(0.0);
        self.telemetry.set_existing_cached(
            &mut caches.compressor_kw,
            hares_types::telemetry_keys::COMPRESSOR_KW,
            compressor_kw,
        );
        self.telemetry.set_existing_cached(
            &mut caches.main_power_kw,
            hares_types::telemetry_keys::MAIN_POWER_KW,
            main_power_kw,
        );
        let fan_total: f64 = self.heads.iter().map(|head| head.last_fan_w).sum();
        self.telemetry.set_existing_cached(
            &mut caches.fan_kw,
            hares_types::telemetry_keys::FAN_KW,
            fan_total,
        );
        self.telemetry.set_existing_cached(
            &mut caches.crankcase_kw,
            hares_types::telemetry_keys::CRANKCASE_KW,
            self.last_crankcase_w,
        );
        self.telemetry.set_existing_cached(
            &mut caches.pan_heater_kw,
            hares_types::telemetry_keys::PAN_HEATER_KW,
            self.last_pan_heater_w,
        );
        for idx in 0..self.heads.len() {
            let (thermal_out, electric, unmet_h, unmet_c, delivered) = {
                let head = &self.heads[idx];
                (
                    head.last_thermal_output_w,
                    head.last_electric_w,
                    head.last_unmet_heating_w,
                    head.last_unmet_cooling_w,
                    head.last_delivery_q_w,
                )
            };
            let keys = &mut self.head_telemetry_keys[idx];
            self.telemetry.set_existing_cached(
                &mut keys.thermal_output_w,
                &keys.thermal_output_key,
                thermal_out,
            );
            self.telemetry
                .set_existing_cached(&mut keys.electric_w, &keys.electric_key, electric);
            self.telemetry.set_existing_cached(
                &mut keys.unmet_heating_w,
                &keys.unmet_heating_key,
                unmet_h,
            );
            self.telemetry.set_existing_cached(
                &mut keys.unmet_cooling_w,
                &keys.unmet_cooling_key,
                unmet_c,
            );
            self.telemetry.set_existing_cached(
                &mut keys.delivered_coil_w,
                &keys.delivered_coil_key,
                delivered,
            );
        }
    }

    fn check_port_slots(&self, ports: &PortSlots) -> crate::Result<()> {
        for &zone in &self.canonical_zone_ids {
            if !ports.thermal.iter().any(|entry| entry.zone == zone) {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': no thermal port slot for zone {}",
                    self.descriptor.name, zone.0
                )));
            }
            if !ports.humidity.iter().any(|entry| entry.zone == zone) {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': no humidity port slot for zone {}",
                    self.descriptor.name, zone.0
                )));
            }
        }
        if ports.electrical_on_bus(self.electrical_bus_id()).is_none() {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{}': no electrical port slot on bus {:?}",
                self.descriptor.name,
                self.electrical_bus_id()
            )));
        }
        Ok(())
    }

    pub(super) fn step_inner(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        self.shrink_to_initialized()?;
        if let Some(err) = self.control_error.take() {
            return Err(err);
        }
        let dt_s = dt.as_secs_f64();
        let n = self.heads.len();
        if n == 0 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{}' has no initialized heads",
                self.descriptor.name
            )));
        }
        // Stage 1 entry check: every head that published an ideal target must
        // have received its matching IdealCapacityForZone this step.
        for idx in 0..n {
            if self.scratch.active_targets[idx].is_some() && self.heads[idx].pending_ideal.is_none()
            {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': head '{}' in zone {} requested ideal capacity but received no IdealCapacityForZone signal this step",
                    self.descriptor.name, self.heads[idx].config.head_id, self.heads[idx].zone.0
                )));
            }
        }
        self.check_port_slots(ports)?;
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.reset();
        let result = self.step_inner_with_scratch(env, dt_s, ports, &mut scratch);
        self.scratch = scratch;
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the nine atomic physics stages share one scratch lifetime and commit boundary"
    )]
    fn step_inner_with_scratch(
        &mut self,
        env: &EnvironmentState,
        dt_s: f64,
        ports: &mut PortSlots,
        scratch: &mut CondenserStepScratch,
    ) -> Result<(), HaresError> {
        let n = self.heads.len();
        // Stage 1: demands from the zone-scoped ideal capacity requests. Only
        // heads that published a direct call this step consume a request; a
        // signal aimed at an idle head cannot manufacture demand.
        for idx in 0..n {
            if scratch.active_targets[idx].is_none() {
                continue;
            }
            if let Some((capacity_w, _degraded)) = self.heads[idx].pending_ideal {
                if !capacity_w.is_finite() {
                    return Err(HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': head '{}' received non-finite ideal capacity",
                        self.descriptor.name, self.heads[idx].config.head_id
                    )));
                }
                if capacity_w > 0.0 {
                    scratch.heating_demands[idx] = capacity_w;
                } else if capacity_w < 0.0 {
                    scratch.cooling_demands[idx] = -capacity_w;
                }
            }
        }
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let availability_fraction = availability.fraction();
        let bus_ok = env.grid.bus_energized(self.electrical_bus_id());
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let compressor_multiplier = self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        let fan_multiplier = secondary_motor_real_multiplier(&FAN_MOTOR_ZIP, bus_voltage_pu);
        // The coil request and final zone heat both use the served fan power;
        // the raw value remains the reference-voltage draw for nominal accounting.
        let effective_load = (self.ctrl_duty_cycle
            * self.ctrl_load_fraction
            * self.dr_duty_cycle
            * self.dr_load_fraction)
            .clamp(0.0, 1.0);
        let f_max = self.max_capacity_fraction.clamp(0.0, 1.0);
        let power_limit_active = self.ctrl_power_limit_w.is_some_and(|limit| limit <= 0.0);

        // Stage 2: fan-aware per-head coil capacity solve.
        let pressure_pa = env.weather.pressure_kpa * 1000.0;
        for idx in 0..n {
            let head = &self.heads[idx];
            let zone = lookup_zone(env, head.zone).map_err(|err| {
                HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': head '{}': {err}",
                    self.descriptor.name, head.config.head_id
                ))
            })?;
            let d_heat = scratch.heating_demands[idx];
            let d_cool = scratch.cooling_demands[idx];
            if d_heat > 0.0 {
                let max_cap = head.config.heating_capacity_w;
                scratch.q_max[idx] = max_cap;
                let q = heating_coil_capacity_w(
                    d_heat,
                    max_cap,
                    head.config.fan_power_w * fan_multiplier,
                );
                scratch.q_caps[idx] = q * effective_load;
            } else if d_cool > 0.0 {
                let max_cap = head.config.cooling_capacity_w;
                scratch.q_max[idx] = max_cap;
                let p_kpa = env.weather.pressure_kpa;
                let zone_temp = zone.temperature_c;
                let w_in = zone.humidity_ratio;
                let flow = head.rated_airflow_m3_s;
                let ao = head.ao;
                let q = cooling_coil_capacity_w(
                    d_cool,
                    max_cap,
                    head.config.fan_power_w * fan_multiplier,
                    |q_w| {
                        let shr = crate::hvac::coil_physics::calculate_shr(
                            zone_temp, w_in, p_kpa, q_w, flow, ao,
                        )
                        .map(|result| result.shr)
                        .map_err(|err| {
                            HaresError::Equipment(format!(
                                "Multi Head Mini Split '{}': head '{}' zone {} cooling SHR solve failed: {err}",
                                self.descriptor.name, head.config.head_id, head.zone.0
                            ))
                        })?;
                        Ok(shr)
                    },
                )
                .map_err(|err| {
                    HaresError::Equipment(format!(
                        "Multi Head Mini Split '{}': head '{}' zone {} cooling coil solve failed: {err}",
                        self.descriptor.name, head.config.head_id, head.zone.0
                    ))
                })?;
                scratch.q_caps[idx] = q * effective_load;
            }
        }

        // Stage 3: mode arbitration and reversal lock.
        let desired_from_arbitration = {
            let input = ModeArbitrationInput {
                priority: &self.config.mode_priority,
                master_index: self.master_head_index,
                heating_demands: &scratch.heating_demands,
                cooling_demands: &scratch.cooling_demands,
            };
            arbitrate_mode(&input)
        };
        let override_mode = self.ctrl_mode_override.map(OutdoorMode::from_override);
        let mut desired = override_mode.unwrap_or(desired_from_arbitration);
        if override_mode == Some(OutdoorMode::Off)
            || !bus_ok
            || effective_load <= 0.0
            || f_max <= 0.0
            || power_limit_active
            || (self
                .heads
                .iter()
                .all(|h| h.mode_override == Some(OperatingMode::Off)))
        {
            desired = OutdoorMode::Off;
        }
        if desired == OutdoorMode::Heating && env.unavailable_periods.zeroes_space_heating() {
            desired = OutdoorMode::Off;
        }
        if desired == OutdoorMode::Cooling && env.unavailable_periods.zeroes_space_cooling() {
            desired = OutdoorMode::Off;
        }
        let last_mode_has_demand = match self.last_non_off_mode {
            Some(OutdoorMode::Heating) => scratch.heating_demands.iter().any(|d| *d > 0.0),
            Some(OutdoorMode::Cooling) => scratch.cooling_demands.iter().any(|d| *d > 0.0),
            _ => false,
        };
        let decision = apply_reversal_lock(
            desired,
            self.active_mode,
            self.last_non_off_mode,
            self.elapsed_since_reversal_s,
            self.config.min_mode_switch_time_s,
            last_mode_has_demand,
        );
        let active_mode = decision.mode;
        let mut elapsed_next = self.elapsed_since_reversal_s + dt_s;
        if decision.reversal_committed {
            elapsed_next = 0.0;
        }
        let last_non_off_new = if active_mode != OutdoorMode::Off {
            Some(active_mode)
        } else {
            self.last_non_off_mode
        };

        // Determine active-mode request and load-weighted entering air.
        let mut total_request = 0.0;
        let mut weight_db = 0.0;
        let mut weight_wb = 0.0;
        for idx in 0..n {
            let heat_active =
                active_mode == OutdoorMode::Heating && scratch.heating_demands[idx] > 0.0;
            let cool_active =
                active_mode == OutdoorMode::Cooling && scratch.cooling_demands[idx] > 0.0;
            if !heat_active && !cool_active {
                scratch.q_caps[idx] = 0.0;
                continue;
            }
            if self.heads[idx].mode_override == Some(OperatingMode::Off) {
                scratch.q_caps[idx] = 0.0;
                continue;
            }
            let q = scratch.q_caps[idx];
            if q <= 0.0 {
                continue;
            }
            let zone = lookup_zone(env, self.heads[idx].zone).map_err(|err| {
                HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': head '{}': {err}",
                    self.descriptor.name, self.heads[idx].config.head_id
                ))
            })?;
            let wb = zone_wet_bulb_c(zone, pressure_pa);
            total_request += q;
            weight_db += q * zone.temperature_c;
            weight_wb += q * wb;
        }
        let entering_db = if total_request > 0.0 {
            weight_db / total_request
        } else {
            20.0
        };
        let entering_wb = if total_request > 0.0 {
            weight_wb / total_request
        } else {
            15.0
        };

        // Defrost composition for the heating mode.
        let discrete_enabled = self.config.defrost.defrost_discrete_cycle
            && self.defrost_tracker.resolves_event_at(dt_s);
        let tracker_before = self.defrost_tracker.clone();
        let continuing = discrete_enabled && tracker_before.is_defrosting();
        let weather_eval = if active_mode == OutdoorMode::Heating && total_request > 0.0 {
            let inputs = DefrostInputs {
                outdoor_db_c: env.weather.outdoor_temp_c,
                outdoor_humidity_ratio: env.weather.outdoor_humidity_ratio,
                pressure_pa,
                inlet_wb_c: Some(entering_wb),
                rated_capacity_w: self.heating_axis.rated_capacity_w(),
                current_capacity_w: total_request,
                runtime_fraction: 1.0,
            };
            Some(evaluate_defrost_weather_for_model(
                &self.config.defrost,
                inputs,
                continuing,
                DefrostPowerModel::VrfEnergyPlus,
            )?)
        } else {
            None
        };
        let mut tracker_after = tracker_before;
        if discrete_enabled {
            let (conditions_favor_frost, time_fraction) = weather_eval
                .as_ref()
                .map(|weather| (weather.active, weather.time_fraction))
                .unwrap_or((false, 0.0));
            tracker_after.advance(
                dt_s,
                time_fraction,
                conditions_favor_frost,
                env.weather.outdoor_temp_c,
            )?;
        }
        let effective_defrost = compose_effective_defrost(
            &self.config.defrost,
            weather_eval.as_ref(),
            discrete_enabled && tracker_after.is_defrosting(),
            tracker_after.ewma_time_fraction,
            discrete_enabled,
        );

        // Stage 4/5: outdoor evaluation.
        let outdoor_eval = if active_mode != OutdoorMode::Off && total_request > 0.0 {
            let axis = match active_mode {
                OutdoorMode::Heating => &self.heating_axis,
                OutdoorMode::Cooling => &self.cooling_axis,
                OutdoorMode::Off => unreachable!(),
            };
            let input = OutdoorEvalInput {
                is_heating: active_mode == OutdoorMode::Heating,
                oat_c: env.weather.outdoor_temp_c,
                entering_db_c: entering_db,
                entering_wb_c: entering_wb,
                total_request_w: total_request,
                f_max,
                defrost: if active_mode == OutdoorMode::Heating {
                    effective_defrost
                } else {
                    EffectiveDefrost::inactive()
                },
            };
            evaluate_outdoor(axis, &input, &mut scratch.fractions, &self.descriptor.name)?
        } else {
            OutdoorEval::default()
        };
        let mut outdoor_eval = outdoor_eval;

        // Stage 6: allocation.
        let axis_piping = match active_mode {
            OutdoorMode::Heating => self.heating_axis.piping_correction_factor,
            OutdoorMode::Cooling => self.cooling_axis.piping_correction_factor,
            OutdoorMode::Off => 1.0,
        };
        let mut available = axis_piping * outdoor_eval.q_eff_w;

        // Apply a positive PowerLimit before allocation so the selected policy
        // distributes the limited capacity rather than rescaling a prior share.
        if let Some(limit) = self.ctrl_power_limit_w
            && limit > 0.0
        {
            let fan_request: f64 = (0..n)
                .map(|idx| {
                    let q = scratch.q_caps[idx];
                    if q > 0.0 {
                        linear_fan_power_w(
                            self.heads[idx].config.fan_power_w,
                            q,
                            scratch.q_max[idx],
                        )
                    } else {
                        0.0
                    }
                })
                .sum();
            let raw_total = outdoor_eval.p_compressor_w + outdoor_eval.p_defrost_w + fan_request;
            if raw_total > limit && raw_total > 0.0 {
                let ratio = (limit / raw_total).clamp(0.0, 1.0);
                available *= ratio;
                outdoor_eval.p_compressor_w *= ratio;
                outdoor_eval.p_defrost_w *= ratio;
                outdoor_eval.rtf *= ratio;
            }
        }

        allocate_in_place(
            self.config.capacity_allocation_policy,
            &scratch.q_caps,
            available,
            &scratch.priorities,
            &scratch.zones,
            &self.head_ids,
            &mut scratch.q_del,
            &mut scratch.sorted_order,
        );

        // Close the positive PowerLimit on the allocated active draw before
        // final delivery, so the shared RTF, latent degradation, and unmet
        // residuals all use the same limited operating point. The
        // pre-allocation scaling above preserves allocation policy ordering;
        // this closure covers the fan power that only materializes after
        // allocation.
        if let Some(limit) = self.ctrl_power_limit_w
            && limit > 0.0
        {
            let fan_raw_sum: f64 = (0..n)
                .map(|idx| {
                    let q = scratch.q_del[idx];
                    if q > 0.0 {
                        linear_fan_power_w(
                            self.heads[idx].config.fan_power_w,
                            q,
                            scratch.q_max[idx],
                        )
                    } else {
                        0.0
                    }
                })
                .sum();
            let active_raw_total = outdoor_eval.p_compressor_w + outdoor_eval.p_defrost_w;
            let active_meter = active_raw_total * compressor_multiplier * availability_fraction;
            let fan_meter = fan_raw_sum * fan_multiplier * availability_fraction;
            let total_active_fan = active_meter + fan_meter;
            if total_active_fan.is_finite() && total_active_fan > limit {
                let ratio = (limit / total_active_fan).clamp(0.0, 1.0) * (1.0 - 1e-12);
                outdoor_eval.p_compressor_w *= ratio;
                outdoor_eval.p_defrost_w *= ratio;
                outdoor_eval.rtf *= ratio;
                for delivered in &mut scratch.q_del {
                    *delivered *= ratio;
                }
            }
        }

        // Stage 7: final head delivery and unmet residuals.
        let shared_rtf = outdoor_eval.rtf;
        for idx in 0..n {
            let head = &self.heads[idx];
            let zone = lookup_zone(env, head.zone).map_err(|err| {
                HaresError::Equipment(format!(
                    "Multi Head Mini Split '{}': head '{}': {err}",
                    self.descriptor.name, head.config.head_id
                ))
            })?;
            let result = &mut scratch.results[idx];
            result.unmet_heating_w = scratch.heating_demands[idx];
            result.unmet_cooling_w = scratch.cooling_demands[idx];
            let q_del = scratch.q_del[idx];
            if q_del <= 0.0 {
                continue;
            }
            let q_max = scratch.q_max[idx];
            match active_mode {
                OutdoorMode::Heating if scratch.heating_demands[idx] > 0.0 => {
                    let fan = linear_fan_power_w(head.config.fan_power_w, q_del, q_max);
                    let fan_heat = fan * fan_multiplier;
                    let h_del = q_del + fan_heat;
                    let served_h = h_del * availability_fraction;
                    result.delivery_q_w = q_del * availability_fraction;
                    result.fan_w_raw = fan;
                    result.thermal_output_w = served_h;
                    result.port_sensible_gain_w = served_h;
                    result.port_latent_gain_w = 0.0;
                    result.cooling_deposit = false;
                    result.unmet_heating_w = (scratch.heating_demands[idx] - served_h).max(0.0);
                }
                OutdoorMode::Cooling if scratch.cooling_demands[idx] > 0.0 => {
                    let p_kpa = env.weather.pressure_kpa;
                    let coil = crate::hvac::coil_physics::calculate_shr(
                        zone.temperature_c,
                        zone.humidity_ratio,
                        p_kpa,
                        q_del,
                        head.rated_airflow_m3_s,
                        head.ao,
                    )
                    .map_err(|err| {
                        HaresError::Equipment(format!(
                            "Multi Head Mini Split '{}': head '{}' zone {} cooling SHR solve failed: {err}",
                            self.descriptor.name, head.config.head_id, head.zone.0
                        ))
                    })?;
                    let shr_final = physics::apply_latent_degradation(
                        coil.shr,
                        shared_rtf,
                        head.config.latent_degradation_gamma,
                    );
                    let fan = linear_fan_power_w(head.config.fan_power_w, q_del, q_max);
                    let fan_heat = fan * fan_multiplier;
                    let sensible_mag = q_del * shr_final;
                    let latent_mag = q_del * (1.0 - shr_final);
                    let c_del = (sensible_mag - fan_heat).max(0.0);
                    let port_sensible = (-sensible_mag + fan_heat) * availability_fraction;
                    let port_latent = -latent_mag * availability_fraction;
                    result.shr = Some(shr_final);
                    result.adp_c = coil.adp_temp_c;
                    result.bypass_factor = coil.bypass_factor;
                    result.delivery_q_w = q_del * availability_fraction;
                    result.fan_w_raw = fan;
                    result.sensible_cooling_mag_w = sensible_mag * availability_fraction;
                    result.latent_cooling_mag_w = latent_mag * availability_fraction;
                    result.thermal_output_w = port_sensible + port_latent;
                    result.port_sensible_gain_w = port_sensible;
                    result.port_latent_gain_w = port_latent;
                    result.moisture_mass_flow_kg_s = if port_latent != 0.0 {
                        port_latent / LATENT_HEAT_VAPORISATION_0C_J_KG
                    } else {
                        0.0
                    };
                    result.cooling_deposit = true;
                    result.unmet_cooling_w =
                        (scratch.cooling_demands[idx] - c_del * availability_fraction).max(0.0);
                }
                _ => {}
            }
        }

        // Stage 8: parasitics, voltage scaling and residual attribution.
        let p_active_raw = outdoor_eval.p_compressor_w + outdoor_eval.p_defrost_w;
        let p_active_w = p_active_raw * compressor_multiplier * availability_fraction;
        let q_active = self
            .zip
            .reactive_var_cached(&self.zip_pf_cache, p_active_w, bus_voltage_pu);
        let p_crankcase_raw = if bus_ok {
            crankcase_power_w(
                self.config.crankcase_heater_w,
                self.config.crankcase_max_temp_c,
                self.config.crankcase_capacity_curve_coeffs,
                env.weather.outdoor_temp_c,
                outdoor_eval.rtf,
            )
        } else {
            0.0
        };
        let p_pan_raw = if bus_ok {
            pan_heater_power_w(
                self.config.pan_heater_w,
                self.config.pan_heater_temp_c,
                env.weather.outdoor_temp_c,
            )
        } else {
            0.0
        };
        let resistive_multiplier = bus_voltage_pu * bus_voltage_pu;
        let p_crankcase = p_crankcase_raw * resistive_multiplier * availability_fraction;
        let p_pan = p_pan_raw * resistive_multiplier * availability_fraction;
        let p_standby_w = p_crankcase + p_pan;
        let pan_heater_on = p_pan > 0.0;

        // Fan real and reactive power, with per-head space_fraction = 1.0.
        let mut fan_total_meter = 0.0;
        for idx in 0..n {
            let fan_real = scratch.results[idx].fan_w_raw * fan_multiplier * availability_fraction;
            let sf = scratch.space_fractions[idx];
            let fan_attrib = sf * fan_real;
            scratch.fan_attrib[idx] = fan_attrib;
            scratch.q_fan[idx] = self.fan_zip.reactive_var_cached(
                &self.fan_zip_pf_cache,
                fan_attrib,
                bus_voltage_pu,
            );
            fan_total_meter += fan_attrib;
        }
        // Active weights.
        let q_del_sum: f64 = scratch.q_del.iter().filter(|q| **q > 0.0).sum();
        if q_del_sum > 0.0 {
            for idx in 0..n {
                scratch.weights_act[idx] = scratch.q_del[idx].max(0.0) / q_del_sum;
            }
        } else if active_mode != OutdoorMode::Off {
            let mut rated_sum = 0.0;
            for idx in 0..n {
                let calls = match active_mode {
                    OutdoorMode::Heating => scratch.heating_demands[idx] > 0.0,
                    OutdoorMode::Cooling => scratch.cooling_demands[idx] > 0.0,
                    OutdoorMode::Off => false,
                };
                if calls {
                    let rated = match active_mode {
                        OutdoorMode::Heating => self.heads[idx].config.heating_capacity_w,
                        OutdoorMode::Cooling => self.heads[idx].config.cooling_capacity_w,
                        OutdoorMode::Off => 0.0,
                    };
                    scratch.weights_act[idx] = rated;
                    rated_sum += rated;
                }
            }
            if rated_sum > 0.0 {
                for weight in &mut scratch.weights_act {
                    *weight /= rated_sum;
                }
            }
        }
        // Standby weights use last_non_off_mode (heating before any active step).
        let standby_mode = last_non_off_new.unwrap_or(OutdoorMode::Heating);
        let mut standby_sum = 0.0;
        for idx in 0..n {
            let rated = match standby_mode {
                OutdoorMode::Heating => self.heads[idx].config.heating_capacity_w,
                OutdoorMode::Cooling => self.heads[idx].config.cooling_capacity_w,
                OutdoorMode::Off => 0.0,
            };
            scratch.weights_standby[idx] = rated;
            standby_sum += rated;
        }
        if standby_sum > 0.0 {
            for weight in &mut scratch.weights_standby {
                *weight /= standby_sum;
            }
        }
        attribute_shared_component(
            p_active_w,
            &scratch.weights_act,
            &scratch.space_fractions,
            &mut scratch.p_act,
        );
        attribute_shared_component(
            p_standby_w,
            &scratch.weights_standby,
            &scratch.space_fractions,
            &mut scratch.p_amb,
        );
        attribute_shared_component(
            q_active,
            &scratch.weights_act,
            &scratch.space_fractions,
            &mut scratch.q_act,
        );
        attribute_shared_component(
            0.0,
            &scratch.weights_standby,
            &scratch.space_fractions,
            &mut scratch.q_amb,
        );

        for idx in 0..n {
            scratch.head_p[idx] = scratch.fan_attrib[idx] + scratch.p_act[idx] + scratch.p_amb[idx];
            scratch.head_q[idx] = scratch.q_fan[idx] + scratch.q_act[idx] + scratch.q_amb[idx];
        }
        let p_meter: f64 = scratch.head_p.iter().sum();
        let q_meter: f64 = scratch.head_q.iter().sum();
        let active_shared_meter: f64 = scratch.p_act.iter().sum();
        let standby_meter: f64 = scratch.p_amb.iter().sum();
        let active_with_fan_meter = active_shared_meter + fan_total_meter;
        let standby_for_channel = last_non_off_new.unwrap_or(OutdoorMode::Heating);
        let (electric_heating_w, electric_cooling_w) = match active_mode {
            OutdoorMode::Heating => {
                let primary = active_with_fan_meter
                    + if standby_for_channel == OutdoorMode::Heating {
                        standby_meter
                    } else {
                        0.0
                    };
                (primary, p_meter - primary)
            }
            OutdoorMode::Cooling => {
                let primary = active_with_fan_meter
                    + if standby_for_channel == OutdoorMode::Cooling {
                        standby_meter
                    } else {
                        0.0
                    };
                (p_meter - primary, primary)
            }
            OutdoorMode::Off => {
                if standby_for_channel == OutdoorMode::Heating {
                    (p_meter, 0.0)
                } else {
                    (0.0, p_meter)
                }
            }
        };
        let thermal_total: f64 = scratch.results.iter().map(|r| r.thermal_output_w).sum();
        let sensible_total: f64 = scratch
            .results
            .iter()
            .map(|r| r.port_sensible_gain_w.min(0.0))
            .sum();
        let latent_total: f64 = scratch.results.iter().map(|r| r.latent_cooling_mag_w).sum();
        let cop = if p_meter > 0.0 && thermal_total.abs() > 0.0 {
            Some(thermal_total.abs() / p_meter)
        } else {
            None
        };
        let main_power_value = (p_meter - fan_total_meter).max(0.0);
        let main_power_w = Some(main_power_value);
        // An idle outdoor unit that still draws crankcase or pan-heater
        // power is in Standby, not Off: the core-output contract forbids
        // non-zero flows in Off mode.
        let operating_mode =
            if active_mode == OutdoorMode::Off && (p_meter != 0.0 || q_meter != 0.0) {
                OperatingMode::Standby
            } else {
                active_mode.as_operating_mode()
            };
        let speed_index = outdoor_eval.stage_index.min(u8::MAX as usize) as u8;
        let nominal_draw = {
            let raw = p_active_raw
                + p_crankcase_raw
                + p_pan_raw
                + scratch.results.iter().map(|r| r.fan_w_raw).sum::<f64>();
            (raw.is_finite() && raw > 0.0).then_some(raw)
        };

        // Stage 9: validate every staged value, complete every fallible port
        // deposit, and only then commit equipment state and publish outputs.
        if !p_meter.is_finite() || !q_meter.is_finite() {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split '{}': non-finite electrical contribution: \
                 active_power_w={p_meter}, reactive_power_var={q_meter}",
                self.descriptor.name
            )));
        }
        for idx in 0..n {
            let result = scratch.results[idx];
            let head_id = self.heads[idx].config.head_id.as_str();
            if let Some(shr) = result.shr {
                ensure_staged_finite(&self.descriptor.name, head_id, "shr", shr)?;
            }
            for (field, value) in [
                ("adp_c", result.adp_c),
                ("bypass_factor", result.bypass_factor),
                ("delivery_q_w", result.delivery_q_w),
                ("thermal_output_w", result.thermal_output_w),
                ("sensible_cooling_mag_w", result.sensible_cooling_mag_w),
                ("latent_cooling_mag_w", result.latent_cooling_mag_w),
                ("fan_w_raw", result.fan_w_raw),
                ("unmet_heating_w", result.unmet_heating_w),
                ("unmet_cooling_w", result.unmet_cooling_w),
                ("port_sensible_gain_w", result.port_sensible_gain_w),
                ("port_latent_gain_w", result.port_latent_gain_w),
                ("moisture_mass_flow_kg_s", result.moisture_mass_flow_kg_s),
                ("head_p", scratch.head_p[idx]),
                ("head_q", scratch.head_q[idx]),
            ] {
                ensure_staged_finite(&self.descriptor.name, head_id, field, value)?;
            }
        }
        for (field, value) in [
            ("electric_heating_w", electric_heating_w),
            ("electric_cooling_w", electric_cooling_w),
            ("thermal_total", thermal_total),
            ("sensible_total", sensible_total),
            ("latent_total", latent_total),
            ("p_crankcase", p_crankcase),
            ("p_pan", p_pan),
            ("p_active_w", p_active_w),
            ("q_meter", q_meter),
            ("plr_raw", outdoor_eval.plr_raw),
            ("plf", outdoor_eval.plf),
            ("rtf", outdoor_eval.rtf),
            ("main_power_w", main_power_value),
            ("cop", cop.unwrap_or(0.0)),
        ] {
            ensure_staged_finite(&self.descriptor.name, "outdoor", field, value)?;
        }

        // Every fallible port operation runs before any equipment state or
        // published output changes; the electrical write is first because it
        // is the only one that can still reject a contribution after the slot
        // check.
        let bus_id = self.electrical_bus_id();
        ports.accumulate(&PortContribution::Electrical {
            active_power_w: p_meter,
            reactive_power_var: q_meter,
            bus_id,
            switchover_unserved_w: 0.0,
        })?;
        for idx in 0..n {
            let result = scratch.results[idx];
            let zone = self.heads[idx].zone;
            if result.thermal_output_w != 0.0 || result.port_sensible_gain_w != 0.0 {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: result.port_sensible_gain_w,
                    radiant_gain_w: 0.0,
                    latent_gain_w: result.port_latent_gain_w,
                    category: if result.cooling_deposit {
                        ThermalCategory::HvacCooling
                    } else {
                        ThermalCategory::HvacHeating
                    },
                })?;
            }
            if result.moisture_mass_flow_kg_s != 0.0 {
                ports.accumulate(&PortContribution::Humidity {
                    zone,
                    moisture_mass_flow_kg_s: result.moisture_mass_flow_kg_s,
                    paired_latent_gain_w: result.port_latent_gain_w,
                })?;
            }
        }

        self.active_mode = active_mode;
        self.last_non_off_mode = last_non_off_new;
        self.elapsed_since_reversal_s = elapsed_next;
        self.pan_heater_on = pan_heater_on;
        self.defrost_tracker = tracker_after;
        if let Some(remaining) = self.dr_duration_remaining_s.as_mut() {
            *remaining = (*remaining - dt_s).max(0.0);
            if *remaining <= 0.0 {
                self.dr_duration_remaining_s = None;
                self.apply_dr_level(DRLevel::Normal);
            }
        }
        for idx in 0..n {
            let result = scratch.results[idx];
            let head = &mut self.heads[idx];
            head.last_shr = result.shr;
            head.last_adp_c = result.adp_c;
            head.last_bypass_factor = result.bypass_factor;
            head.last_delivery_q_w = result.delivery_q_w;
            head.last_thermal_output_w = result.thermal_output_w;
            head.last_sensible_cooling_w = if result.cooling_deposit {
                result.port_sensible_gain_w.min(0.0)
            } else {
                0.0
            };
            head.last_coil_sensible_cooling_w = result.sensible_cooling_mag_w;
            head.last_latent_cooling_w = result.latent_cooling_mag_w;
            head.last_electric_w = scratch.head_p[idx];
            head.last_reactive_var = scratch.head_q[idx];
            head.last_unmet_heating_w = result.unmet_heating_w;
            head.last_unmet_cooling_w = result.unmet_cooling_w;
            head.last_fan_w = scratch.fan_attrib[idx];
        }
        self.last_operating_mode = operating_mode;
        self.last_electric_w = p_meter;
        self.last_reactive_var = q_meter;
        self.last_thermal_output_w = Some(thermal_total);
        self.last_sensible_cooling_w = Some(sensible_total);
        self.last_latent_cooling_w = Some(-latent_total);
        self.last_cop = cop;
        self.last_main_power_w = main_power_w;
        self.last_electric_heating_w = electric_heating_w;
        self.last_electric_cooling_w = electric_cooling_w;
        self.last_nominal_draw_w = nominal_draw;
        self.last_speed_index = speed_index;
        self.last_plr = outdoor_eval.plr_raw;
        self.last_plf = outdoor_eval.plf;
        self.last_rtf = outdoor_eval.rtf;
        self.last_defrost_active = outdoor_eval.defrost_active;
        self.last_crankcase_w = p_crankcase;
        self.last_pan_heater_w = p_pan;
        self.publish_current_values_to_outputs_and_telemetry();
        Ok(())
    }
}
