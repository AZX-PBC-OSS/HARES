//! PriceOptimizer -- TOU-aware charging with day-boundary cached thresholds.

use std::sync::Arc;

use chrono::Datelike;

use super::preference::{ChargingPreference, DecisionContext, PreferenceVote};

pub struct PriceOptimizer {
    charge_percentile: f64,
    discharge_percentile: f64,
    price_schedule: Option<Arc<[f64]>>,
    steps_per_day: usize,
    charge_threshold: f64,
    discharge_threshold: f64,
    current_day: u32,
}

impl PriceOptimizer {
    pub fn new(
        charge_percentile: f64,
        discharge_percentile: f64,
        price_schedule: Option<Arc<[f64]>>,
        steps_per_day: usize,
    ) -> Self {
        Self {
            charge_percentile,
            discharge_percentile,
            price_schedule,
            steps_per_day,
            charge_threshold: 0.0,
            discharge_threshold: f64::INFINITY,
            current_day: u32::MAX,
        }
    }

    fn ensure_thresholds(&mut self, ctx: &DecisionContext) {
        let day = ctx.env.civil_time().ordinal0();
        if day == self.current_day {
            return;
        }
        self.current_day = day;

        let Some(prices) = &self.price_schedule else {
            return;
        };

        let day_of_year = day as usize;
        let start = day_of_year * self.steps_per_day;
        let end = (start + self.steps_per_day).min(prices.len());

        if start >= prices.len() || start >= end {
            return;
        }

        let today = &prices[start..end];
        self.charge_threshold = compute_percentile(today, self.charge_percentile);
        self.discharge_threshold = compute_percentile(today, self.discharge_percentile);
    }
}

fn compute_percentile(prices: &[f64], percentile: f64) -> f64 {
    if prices.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = prices.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((percentile * (sorted.len() - 1) as f64).round() as usize).min(sorted.len() - 1);
    sorted[idx]
}

impl ChargingPreference for PriceOptimizer {
    fn score(&mut self, ctx: &DecisionContext) -> PreferenceVote {
        self.ensure_thresholds(ctx);

        // The two legs price the rates they trade at: charging pays the
        // import rate, discharging (an export decision) earns the export
        // rate. A missing channel never reads as a fabricated $0/kWh -
        // the leg stands down and the actor's decide-time gate reports
        // the missing channel unhealthy.
        let import_price = ctx.env.price_signal.electricity_price;
        let export_price = ctx.env.price_signal.export_price;

        if let Some(price) = import_price
            && price <= self.charge_threshold
        {
            // Cheap price -- encourage charging
            let urgency = if self.charge_threshold > 0.0 {
                1.0 - (price / self.charge_threshold).min(1.0)
            } else {
                1.0
            };
            PreferenceVote {
                target_soc: None,
                power_w: Some(ctx.max_charge_w),
                departure_hour: None,
                min_soc: None,
                max_soc: None,
                score: 2.0 + urgency,
                label: "price:charge",
            }
        } else if let Some(price) = export_price
            && price >= self.discharge_threshold
        {
            // Expensive export credit -- encourage discharge
            let urgency = if self.discharge_threshold > 0.0 {
                ((price / self.discharge_threshold) - 1.0).min(1.0)
            } else {
                1.0
            };
            PreferenceVote {
                target_soc: None,
                power_w: Some(-ctx.max_discharge_w),
                departure_hour: None,
                min_soc: None,
                max_soc: None,
                score: 2.0 + urgency,
                label: "price:discharge",
            }
        } else {
            PreferenceVote::idle("price:neutral")
        }
    }

    fn name(&self) -> &'static str {
        "PriceOptimizer"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::testing::TestEnvBuilder;
    use hares_types::PriceSignal;

    fn make_ctx_with_price(env: &hares_types::EnvironmentState) -> DecisionContext<'_> {
        DecisionContext {
            current_soc: 0.5,
            capacity_j: 60.0,
            max_charge_w: 7.2,
            max_discharge_w: 5.0,
            env,
            current_minute: 720,
            next_departure_minute: None,
            time_res_minutes: 1.0,
            observed_charge_derate: None,
            pack_preconditioning: None,
            pack_temp_c: None,
            home_plugged_in: false,
        }
    }

    #[test]
    fn charges_at_low_price() {
        // 24 steps/day, prices for day 0
        let prices: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.02),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        assert!(vote.score > 0.0);
        assert_eq!(vote.label, "price:charge");
        assert!(vote.power_w.unwrap() > 0.0);
    }

    #[test]
    fn discharges_at_high_price() {
        let prices: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                export_price: Some(0.20),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        assert!(vote.score > 0.0);
        assert_eq!(vote.label, "price:discharge");
        assert!(vote.power_w.unwrap() < 0.0);
    }

    /// The discharge vote is an export decision and prices the rate the
    /// export earns: an import price deep in the discharge tier with the
    /// export credit below it does not discharge (under NetBilling the
    /// two rates diverge and the export decision tracks the credit).
    #[test]
    fn discharge_votes_price_against_the_export_rate() {
        let prices: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        // Import 0.20 is at the discharge threshold; the export credit
        // 0.05 is not. The vote must not discharge on the import rate.
        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.20),
                export_price: Some(0.05),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        assert_eq!(
            vote.label, "price:neutral",
            "the discharge vote prices the export credit (0.05 below the \
             threshold), not the import rate (0.20 at it)"
        );
        assert!(vote.power_w.is_none());
    }

    /// The fall-through the actor's decide-time gate contains: the
    /// import channel present with the export channel missing prices no
    /// discharge. The discharge vote is an export decision and prices
    /// the rate the export earns; with that channel unpublished the leg
    /// stands down and the vote idles neutral (a run never reaches this
    /// shape - the gate reports the missing export channel unhealthy
    /// before any vote is consulted, and a tariff evaluator publishes
    /// both channels - but the vote-level semantics are pinned so a
    /// refactor cannot silently price the discharge on a missing
    /// channel).
    #[test]
    fn missing_export_channel_falls_through_to_neutral() {
        let prices: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        // Import 0.80 sits above the discharge threshold; the export
        // channel is missing. The vote must not discharge on the import
        // rate, and a missing channel is not a fabricated $0 credit.
        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.80),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        assert_eq!(
            vote.label, "price:neutral",
            "present import and missing export must fall through to neutral, not \
             price the discharge off the import rate"
        );
        assert!(vote.power_w.is_none());
    }

    /// The stand-down the actor's decide-time gate contains: a missing
    /// import channel is never read as a fabricated $0/kWh. The charge
    /// leg's pre-fix substitution charged on every missing-price step
    /// ($0 is below any threshold); the leg stands down instead (a run
    /// never reaches this shape - the gate reports the missing import
    /// channel unhealthy first - but the vote-level semantics are
    /// pinned so a refactor cannot silently restore the substitution).
    #[test]
    fn missing_import_channel_does_not_substitute_a_zero_price_charge() {
        let prices: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        // Both channels missing: the charge leg must not fire on a $0
        // substitution (the pre-fix behavior, $0 below any threshold),
        // and the discharge leg has no credit to price either.
        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal::default())
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        assert_ne!(
            vote.label, "price:charge",
            "a missing import channel must stand the charge leg down, not read \
             as a fabricated $0/kWh"
        );
        assert_eq!(vote.label, "price:neutral");
        assert!(vote.power_w.is_none());
    }

    #[test]
    fn neutral_at_mid_price() {
        let prices: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        assert_eq!(vote.label, "price:neutral");
        assert!(vote.power_w.is_none());
    }

    #[test]
    fn day_boundary_caching() {
        let mut prices = vec![0.0; 48];
        // Day 0: all 0.10
        for p in prices.iter_mut().take(24) {
            *p = 0.10;
        }
        // Day 1: all 0.50
        for p in prices.iter_mut().skip(24) {
            *p = 0.50;
        }

        let mut pref = PriceOptimizer::new(0.25, 0.75, Some(prices.into()), 24);

        // Day 0
        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);
        // All prices same = threshold is 0.10, so price == threshold is charge
        assert_eq!(vote.label, "price:charge");

        // Verify the day was cached
        assert_eq!(pref.current_day, 0);

        // Day 1: prices are all 0.50, so thresholds should change.
        let env_day1 = TestEnvBuilder::new()
            .date(2026, 1, 2) // day ordinal = 1
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.50),
                ..Default::default()
            })
            .build();
        let ctx_day1 = make_ctx_with_price(&env_day1);
        let vote_day1 = pref.score(&ctx_day1);
        assert_eq!(pref.current_day, 1, "day should advance to 1");
        // All day-1 prices are 0.50, so charge_threshold = 0.50.
        // price 0.50 <= 0.50 → charge
        assert_eq!(vote_day1.label, "price:charge");
    }

    #[test]
    fn price_threshold_day_follows_the_civil_clock() {
        let mut prices = vec![0.05; 24];
        prices.extend(vec![0.30; 24]);
        let prices: Arc<[f64]> = prices.into();
        let mut standard = PriceOptimizer::new(0.25, 0.75, Some(Arc::clone(&prices)), 24);
        let mut civil = PriceOptimizer::new(0.25, 0.75, Some(prices), 24);
        let mut env = TestEnvBuilder::new()
            .date(2026, 1, 1)
            .hour(23)
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .build();

        let standard_vote = standard.score(&make_ctx_with_price(&env));
        assert_eq!(standard_vote.label, "price:neutral");

        env.dst_offset_secs = 3600;
        let civil_vote = civil.score(&make_ctx_with_price(&env));
        assert_eq!(civil_vote.label, "price:charge");
        assert_eq!(civil.current_day, 1);
    }

    #[test]
    fn compute_percentile_empty_returns_zero() {
        assert!((compute_percentile(&[], 0.5) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn compute_percentile_single_element() {
        assert!((compute_percentile(&[0.42], 0.5) - 0.42).abs() < 1e-9);
        assert!((compute_percentile(&[0.42], 0.0) - 0.42).abs() < 1e-9);
        assert!((compute_percentile(&[0.42], 1.0) - 0.42).abs() < 1e-9);
    }

    #[test]
    fn compute_percentile_at_zero_and_one() {
        let prices = [0.10, 0.20, 0.30, 0.40, 0.50];
        assert!((compute_percentile(&prices, 0.0) - 0.10).abs() < 1e-9);
        assert!((compute_percentile(&prices, 1.0) - 0.50).abs() < 1e-9);
    }

    // Finding 4: different price schedules produce different decisions
    #[test]
    fn different_price_schedules_produce_different_decisions() {
        // Same electricity_price=0.10.
        // Schedule A: spread 0.00..0.23 → charge_threshold(25th)≈0.06, discharge_threshold(75th)≈0.17
        //   0.10 > 0.06 and 0.10 < 0.17 → neutral
        // Schedule B: all 0.20 → charge_threshold=0.20, 0.10 <= 0.20 → charge
        let schedule_a: Vec<f64> = (0..24).map(|i| i as f64 * 0.01).collect();
        let schedule_b: Vec<f64> = vec![0.20; 24];

        let mut pref_a = PriceOptimizer::new(0.25, 0.75, Some(schedule_a.into()), 24);
        let mut pref_b = PriceOptimizer::new(0.25, 0.75, Some(schedule_b.into()), 24);

        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);

        let vote_a = pref_a.score(&ctx);
        let vote_b = pref_b.score(&ctx);

        assert_eq!(
            vote_a.label, "price:neutral",
            "0.10 between thresholds → neutral"
        );
        assert_eq!(
            vote_b.label, "price:charge",
            "0.10 <= threshold 0.20 → charge"
        );
    }

    #[test]
    fn no_price_schedule_uses_defaults() {
        let mut pref = PriceOptimizer::new(0.25, 0.75, None, 24);

        let env = TestEnvBuilder::new()
            .with_price_signal(PriceSignal {
                electricity_price: Some(0.10),
                ..Default::default()
            })
            .build();
        let ctx = make_ctx_with_price(&env);
        let vote = pref.score(&ctx);

        // charge_threshold defaults to 0.0, so 0.10 > 0.0
        // discharge_threshold defaults to INF, so 0.10 < INF
        assert_eq!(vote.label, "price:neutral");
    }
}
