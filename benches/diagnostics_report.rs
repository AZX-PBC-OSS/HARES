//! The per-step diagnostics recording: what a run that requests the
//! diagnostics report pays per step, against a run that does not.
//!
//! Both arms run the same one-day two-zone model at the same verbosity
//! with output on; the only difference is the diagnostics request. The
//! measurement boundary, arm by arm:
//!
//! - Once per arm, untimed: `DwellingBlueprint::from_config` parses the
//!   HPXML, weather, schedule, and defaults.
//! - Per iteration, in the untimed `iter_batched_ref` setup:
//!   `blueprint.build()` assembles the dwelling (the fixture disables
//!   warm-up, so the build is assembly alone).
//! - Timed: `engine.run_dwelling`, the 1,440 one-minute steps, the
//!   diagnostics report's per-step recording and write, and the run's
//!   finalisation. `iter_batched_ref` drops both the result's
//!   `Arc<RunResult>` and the dwelling after the measured region.
//!
//! The without side pays nothing for the diagnostics (no schema columns,
//! no per-step capture); the with side's delta over it is the diagnostics'
//! per-step recording cost: the zone and port reads and the frame writes.

use std::time::Duration;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use hares_core::{DwellingBlueprint, SimulationEngine};

mod common;

fn bench_diagnostics_report(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let engine = SimulationEngine::new();
    let mut group = c.benchmark_group("diagnostics_report");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(2));
    group.measurement_time(Duration::from_secs(6));

    for (label, diagnostics) in [("without", false), ("with", true)] {
        for arm in common::PROFILE_ARMS {
            let output = temp
                .path()
                .join(format!("bench-{label}-{}.csv", arm.profile));
            // The input parse runs once per arm, outside the timed region:
            // the iteration pays only the assembly (untimed setup) and the
            // run (timed).
            let blueprint = DwellingBlueprint::from_config(common::cz4a_config(
                diagnostics,
                &output,
                arm.profile,
            ))
            .expect("diagnostics benchmark blueprint");
            let sim_config = blueprint.settings().sim_config.clone();
            group.bench_function(arm.id(format!("simulate/{label}")), |b| {
                b.iter_batched_ref(
                    || blueprint.build().expect("diagnostics benchmark dwelling"),
                    |dwelling| {
                        engine
                            .run_dwelling(dwelling, &sim_config)
                            .expect("diagnostics benchmark run")
                    },
                    BatchSize::PerIteration,
                );
            });
        }
    }

    group.finish();
}

criterion_group!(benches, bench_diagnostics_report);
criterion_main!(benches);
