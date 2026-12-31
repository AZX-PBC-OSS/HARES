use super::*;

/// Solves the combined nonlinear interior-exchange ideal-capacity root for
/// the pre-transfer zone sensible input `z` whose fully corrected step lands
/// `target_c`, given a proven bracket-capable safeguarded Newton solve.
pub(in crate::thermal_solver) fn solve_interior_exchange_capacity_root<F>(
    target_c: f64,
    total: f64,
    gain: f64,
    evaluate_error: &mut Option<HaresError>,
    evaluate: &mut F,
) -> Result<f64, HaresError>
where
    F: FnMut(f64) -> Result<(f64, Option<f64>), HaresError>,
{
    let tolerance = INTERIOR_EXCHANGE_CAPACITY_TEMP_TOLERANCE_K;
    let error = std::cell::RefCell::new(None::<HaresError>);
    let mut last_point: Option<(f64, f64)> = None;
    let mut cache: [(u64, f64, f64); 8] = [(0, f64::NAN, f64::NAN); 8];
    let mut cache_valid = [false; 8];
    let mut cache_next = 0_usize;
    let mut eval_count = 0usize;
    let mut eval = |z: f64| -> ScalarSample {
        eval_count += 1;
        let bits = z.to_bits();
        for (slot, &(cached_bits, cached_residual, cached_derivative)) in cache.iter().enumerate() {
            if cache_valid[slot] && cached_bits == bits {
                return ScalarSample {
                    residual: cached_residual,
                    derivative: cached_derivative,
                };
            }
        }
        match evaluate(z) {
            Ok((zone_temp, derivative_hint)) => {
                let residual = zone_temp - target_c;
                let derivative = derivative_hint
                    .filter(|slope| slope.is_finite() && *slope > 0.0)
                    .or_else(|| {
                        last_point.and_then(|(previous_z, previous_residual)| {
                            let dz = z - previous_z;
                            if dz.abs() > 1e-12 {
                                let slope = (residual - previous_residual) / dz;
                                (slope.is_finite() && slope > 0.0).then_some(slope)
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or(gain);
                last_point = Some((z, residual));
                cache[cache_next] = (bits, residual, derivative);
                cache_valid[cache_next] = true;
                cache_next = (cache_next + 1) % cache.len();
                ScalarSample {
                    residual,
                    derivative,
                }
            }
            Err(err) => {
                *error.borrow_mut() = Some(err);
                ScalarSample {
                    residual: 0.0,
                    derivative: gain,
                }
            }
        }
    };

    let initial_residual = eval(total);
    if let Some(err) = error.borrow_mut().take() {
        *evaluate_error = Some(err);
        return Err(HaresError::Envelope(
            "interior exchange capacity evaluation failed".into(),
        ));
    }
    if initial_residual.residual.abs() <= tolerance {
        return Ok(total);
    }
    let initial_derivative =
        if initial_residual.derivative.is_finite() && initial_residual.derivative > 0.0 {
            initial_residual.derivative
        } else {
            gain
        };
    let initial_step = if initial_residual.residual.is_finite() {
        (initial_residual.residual / initial_derivative)
            .abs()
            .max(INTERIOR_EXCHANGE_CAPACITY_MIN_X_TOL_W)
    } else {
        INTERIOR_EXCHANGE_CAPACITY_INITIAL_STEP_W
    };
    let direction = if initial_residual.residual > 0.0 {
        -1.0
    } else {
        1.0
    };
    let mut previous_z = total;
    let mut previous_residual = initial_residual.residual;
    let mut direction = direction;
    let mut span = initial_step;
    let mut bracket: Option<(f64, f64, f64, f64)> = None;
    for _ in 0..INTERIOR_EXCHANGE_CAPACITY_MAX_BRACKET_STEPS {
        let z = previous_z + direction * span;
        let sample = eval(z);
        if let Some(err) = error.borrow_mut().take() {
            *evaluate_error = Some(err);
            return Err(HaresError::Envelope(
                "interior exchange capacity evaluation failed".into(),
            ));
        }
        if sample.residual.abs() <= tolerance {
            return Ok(z);
        }
        if sample.residual == 0.0 {
            return Ok(z);
        }
        if (sample.residual < 0.0) != (previous_residual < 0.0) {
            bracket = Some(if previous_z <= z {
                (previous_z, z, previous_residual, sample.residual)
            } else {
                (z, previous_z, sample.residual, previous_residual)
            });
            break;
        }
        let dz = z - previous_z;
        let dr = sample.residual - previous_residual;
        let slope = if sample.derivative.is_finite() && sample.derivative > 0.0 {
            sample.derivative
        } else if dz.is_finite()
            && dr.is_finite()
            && dz * dr > 0.0
            && (dr / dz).is_finite()
            && dr / dz > 0.0
        {
            dr / dz
        } else {
            gain
        };
        let next_span = (sample.residual.abs() / slope).max(1e-9);
        span = if next_span.is_finite() {
            next_span.min(span * 4.0)
        } else {
            span * 2.0
        };
        if !span.is_finite() || span <= 0.0 {
            break;
        }
        previous_z = z;
        previous_residual = sample.residual;
        direction = if previous_residual > 0.0 { -1.0 } else { 1.0 };
    }
    let Some((mut lo, mut hi, mut residual_lo, mut residual_hi)) = bracket else {
        return Err(HaresError::Envelope(format!(
            "interior exchange capacity fold could not bracket the target {target_c} C from \
             total {total} W (last z={previous_z} W, residual={previous_residual} K)"
        )));
    };
    // The capacity temperature is nearly affine in the zone input; a secant
    // step from the certified bracket reaches the root in one or two
    // evaluations for smooth cases. Fall back to the safeguarded Newton kernel
    // when the secant residual has not met the landing tolerance.
    for _ in 0..2 {
        let denominator = residual_hi - residual_lo;
        if !(denominator.is_finite() && denominator != 0.0) {
            break;
        }
        let secant = hi - residual_hi * (hi - lo) / denominator;
        if !(secant.is_finite() && secant > lo && secant < hi) {
            break;
        }
        let sample = eval(secant);
        if let Some(err) = error.borrow_mut().take() {
            return Err(err);
        }
        if sample.residual.abs() <= tolerance {
            return Ok(secant);
        }
        if (sample.residual < 0.0) == (residual_lo < 0.0) {
            lo = secant;
            residual_lo = sample.residual;
        } else {
            hi = secant;
            residual_hi = sample.residual;
        }
    }
    let initial = if residual_lo.abs() <= residual_hi.abs() {
        lo
    } else {
        hi
    };
    let x_tol_w = (tolerance / (8.0 * gain))
        .abs()
        .max(INTERIOR_EXCHANGE_CAPACITY_MIN_X_TOL_W);
    let eval_cell = std::cell::RefCell::new(&mut eval);
    let outcome = safeguarded_newton_with_stats_early_certification(
        lo,
        hi,
        initial,
        x_tol_w,
        INTERIOR_EXCHANGE_CAPACITY_MAX_ITERATIONS,
        |x| (eval_cell.borrow_mut())(x),
    )
    .map_err(|err| {
        HaresError::Envelope(format!(
            "interior exchange capacity fold failed to converge for target {target_c} C on \
             bracket [{lo}, {hi}] W: {err}"
        ))
    })?;
    if let Some(err) = error.borrow_mut().take() {
        return Err(err);
    }
    if outcome.residual.abs() > tolerance {
        return Err(HaresError::Envelope(format!(
            "interior exchange capacity fold landed {:.3e} K from target {target_c} C at {} W \
             (tolerance {tolerance} K)",
            outcome.residual, outcome.root
        )));
    }
    Ok(outcome.root)
}

/// Whether `target_c` is a physical zone-air temperature at which the dynamic
/// window correlation and exact-T^4 correction are meaningful. Disabled
/// thermostat sentinels fall outside it and skip the nonlinear projection.
#[must_use]
pub(in crate::thermal_solver) fn interior_exchange_target_is_physical(target_c: f64) -> bool {
    (-73.15..=126.85).contains(&target_c)
}
