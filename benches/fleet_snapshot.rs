//! The fleet snapshot bench: what a whole-fleet capture and restore costs
//! through the three representations the `HARESFS\0` feature compares.
//!
//! The JSON arm is the pre-feature path: each home's `DwellingCheckpoint`
//! serialized to JSON bytes (`to_json_bytes`) and parsed back
//! (`deserialize_gated`), the per-home form a fleet's file checkpoints carry.
//! The postcard arm is the new byte path (`snapshot_state` / `restore_state`),
//! one `HARESFS\0` frame over the selected homes. The handle arm is the typed
//! in-memory path (`snapshot` / `restore`), which skips the outer wire
//! encoding and decoding.
//!
//! The rosters bound the cost's shape at 10, 100 and 500 homes, plus one
//! `Destination::Memory` report arm at 100 homes whose checkpoint carries the
//! homes' recorded rows. Encoded bytes per home and a fresh-process `VmHWM`
//! are reported by the one-shot mode (`HARES_FLEET_SNAPSHOT_ONCE=<homes>`):
//! one representation per fresh process, so each process's high-water mark is
//! that representation's own capture/restore workload rather than several
//! resident rosters' combined peak. `HARES_FLEET_SNAPSHOT_REPR` names the
//! representation (`json`, `postcard`, `postcard-report`, `handle`); left
//! unset, the mode spawns one fresh process per representation so a single
//! command prints the whole comparison. The timed regions keep the captures'
//! large drops outside the measurement (`iter_batched` with
//! `BatchSize::PerIteration`, so each captured output drops after the stopwatch
//! without retaining batched outputs inside the timed region), and the
//! fixture's round-trip witness
//! (`common::assert_fleet_snapshot_round_trip`) runs once before anything is
//! timed so the bench cannot time a path that no longer round-trips.
//!
//! There are zero wall-clock pass/fail assertions: the timings are Criterion's
//! report, and the witness asserts only state equality.

mod common;
#[path = "fleet_restore_timing.rs"]
mod fleet_restore_timing;

use std::path::Path;
use std::time::Duration;

use criterion::{
    BatchSize, BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use hares_fleet::FleetSnapshot;

use common::{SNAPSHOT_STEPS, json_restore, json_snapshot};

/// Whether the one-shot report mode is requested: `HARES_FLEET_SNAPSHOT_ONCE`
/// set to a home count.
fn one_shot_requested() -> bool {
    std::env::var("HARES_FLEET_SNAPSHOT_ONCE").is_ok()
}

/// The three representations at one roster size, with the two encoded byte
/// counts the throughput is read against.
fn bench_size(
    group: &mut BenchmarkGroup<'_, WallTime>,
    dir: &Path,
    homes: usize,
    memory_report: bool,
    profile_arm: common::ProfileArm,
) {
    let label = format!(
        "{} {}",
        profile_arm.profile,
        if memory_report {
            "memory report"
        } else {
            "no report"
        }
    );
    let mut fleet = common::snapshot_fleet(dir, homes, memory_report, profile_arm.profile);
    common::step_fleet(&mut fleet, SNAPSHOT_STEPS, &label);
    let mut dwellings = common::snapshot_dwellings(dir, homes, memory_report, profile_arm.profile);
    common::step_dwellings(&mut dwellings, SNAPSHOT_STEPS, &label);

    let json = json_snapshot(&dwellings);
    let json_bytes: u64 = json.iter().map(|bytes| bytes.len() as u64).sum();
    let frame = fleet
        .snapshot_state(None)
        .expect("the snapshot bench's frame captures");
    let frame_bytes = frame.len() as u64;

    group.throughput(Throughput::Bytes(json_bytes));
    group.bench_function(
        BenchmarkId::new("json_snapshot", profile_arm.id(homes)),
        |b| {
            b.iter_batched(
                || (),
                |_| json_snapshot(&dwellings),
                BatchSize::PerIteration,
            );
        },
    );

    group.throughput(Throughput::Bytes(json_bytes));
    group.bench_function(
        BenchmarkId::new("json_restore", profile_arm.id(homes)),
        |b| {
            b.iter(|| json_restore(&mut dwellings, &json));
        },
    );

    group.throughput(Throughput::Bytes(frame_bytes));
    group.bench_function(
        BenchmarkId::new("postcard_snapshot", profile_arm.id(homes)),
        |b| {
            b.iter_batched(
                || (),
                |_| {
                    fleet
                        .snapshot_state(None)
                        .expect("the snapshot bench's frame captures")
                },
                BatchSize::PerIteration,
            );
        },
    );

    group.throughput(Throughput::Bytes(frame_bytes));
    group.bench_function(
        BenchmarkId::new("postcard_restore", profile_arm.id(homes)),
        |b| {
            b.iter(|| {
                fleet
                    .restore_state(&frame, None)
                    .expect("the snapshot bench's frame restores")
            });
        },
    );

    group.throughput(Throughput::Elements(1));
    group.bench_function(
        BenchmarkId::new("handle_snapshot", profile_arm.id(homes)),
        |b| {
            b.iter_batched(
                || (),
                |_| fleet.snapshot(None).expect("the snapshot bench captures"),
                BatchSize::PerIteration,
            );
        },
    );

    // The typed handle is consumed by the restore, so the setup decodes the
    // captured frame into a fresh handle each iteration (untimed) and the
    // timed region is the in-memory restore alone.
    group.throughput(Throughput::Elements(1));
    group.bench_function(
        BenchmarkId::new("handle_restore", profile_arm.id(homes)),
        |b| {
            b.iter_batched(
                || FleetSnapshot::from_bytes(&frame).expect("the snapshot bench's frame decodes"),
                |snapshot| {
                    fleet
                        .restore(snapshot, None)
                        .expect("the snapshot bench's handle restores")
                },
                BatchSize::LargeInput,
            );
        },
    );
}

/// The snapshot representations the one-shot mode measures, one fresh
/// process each so the process's `VmHWM` is that representation's own
/// capture/restore workload rather than several resident rosters'.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Representation {
    Json,
    Postcard,
    /// The postcard frame of a fleet whose homes carry a `Destination::Memory`
    /// report, the report rows the frame adds to the same roster.
    PostcardReport,
    Handle,
}

impl Representation {
    /// Every representation, in report order.
    const ALL: [Representation; 4] = [
        Representation::Json,
        Representation::Postcard,
        Representation::PostcardReport,
        Representation::Handle,
    ];

    /// The `HARES_FLEET_SNAPSHOT_REPR` value selecting this representation.
    fn name(self) -> &'static str {
        match self {
            Representation::Json => "json",
            Representation::Postcard => "postcard",
            Representation::PostcardReport => "postcard-report",
            Representation::Handle => "handle",
        }
    }

    /// The representation `value` names, refusing an unrecognised value
    /// rather than measuring a silently different workload.
    fn parse(value: &str) -> Representation {
        Representation::ALL
            .into_iter()
            .find(|repr| repr.name() == value)
            .unwrap_or_else(|| {
                panic!(
                    "HARES_FLEET_SNAPSHOT_REPR must be `json`, `postcard`, \
                     `postcard-report` or `handle`, got {value:?}"
                )
            })
    }
}

/// The one-shot report mode: one roster size and one representation per fresh
/// process, so each printed `VmHWM` attributes to that representation's
/// capture/restore workload. With no `HARES_FLEET_SNAPSHOT_REPR`, this process
/// spawns one fresh child per representation and prints all four lines; with a
/// representation named, this process runs that one workload.
fn run_snapshot_once() {
    let homes = common::parse_snapshot_home_count(
        &std::env::var("HARES_FLEET_SNAPSHOT_ONCE").expect("checked above"),
    )
    .expect("HARES_FLEET_SNAPSHOT_ONCE must be a positive home count")
    .get();
    match std::env::var("HARES_FLEET_SNAPSHOT_REPR") {
        Ok(value) => run_representation_once(Representation::parse(&value), homes),
        Err(_) => run_every_representation_once(homes),
    }
}

/// One fresh process per representation: the parent runs no workload of its
/// own, so each child's `VmHWM` is the representation it was asked for.
fn run_every_representation_once(homes: usize) {
    let exe = std::env::current_exe().expect("the bench binary's path");
    for repr in Representation::ALL {
        let status = std::process::Command::new(&exe)
            .env("HARES_FLEET_SNAPSHOT_ONCE", homes.to_string())
            .env("HARES_FLEET_SNAPSHOT_REPR", repr.name())
            .status()
            .unwrap_or_else(|err| panic!("the {} one-shot child starts: {err}", repr.name()));
        assert!(
            status.success(),
            "the {} one-shot child exits {status}",
            repr.name()
        );
    }
}

/// One representation's capture/restore workload at `homes`, then its encoded
/// bytes per home (where the representation encodes) and the process's
/// `VmHWM`.
fn run_representation_once(repr: Representation, homes: usize) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    // The one-shot diagnostic measures the unsuffixed Fast arm.
    let profile = common::FAST_ARM.profile;
    let encoded = match repr {
        Representation::Json => {
            let mut dwellings = common::snapshot_dwellings(dir, homes, false, profile);
            common::step_dwellings(&mut dwellings, SNAPSHOT_STEPS, "one-shot json dwellings");
            let json = json_snapshot(&dwellings);
            json_restore(&mut dwellings, &json);
            Some(json.iter().map(Vec::len).sum::<usize>())
        }
        Representation::Postcard | Representation::PostcardReport => {
            let mut fleet =
                common::snapshot_fleet(dir, homes, repr == Representation::PostcardReport, profile);
            common::step_fleet(&mut fleet, SNAPSHOT_STEPS, "one-shot fleet");
            let frame = fleet
                .snapshot_state(None)
                .expect("the one-shot fleet snapshots");
            fleet
                .restore_state(&frame, None)
                .expect("the one-shot fleet restores");
            Some(frame.len())
        }
        Representation::Handle => {
            let mut fleet = common::snapshot_fleet(dir, homes, false, profile);
            common::step_fleet(&mut fleet, SNAPSHOT_STEPS, "one-shot fleet");
            let snapshot = fleet.snapshot(None).expect("the one-shot fleet snapshots");
            fleet
                .restore(snapshot, None)
                .expect("the one-shot fleet restores");
            None
        }
    };

    let sizes = match encoded {
        Some(bytes) => format!(
            "{bytes} bytes ({:.0} B/home), ",
            bytes as f64 / homes as f64
        ),
        None => String::new(),
    };
    let rss = match common::peak_rss_kb() {
        Some(kb) => format!("{kb} kB"),
        None => "unavailable".to_string(),
    };
    println!(
        "fleet_snapshot_once[{}]: {homes} homes: {sizes}VmHWM {rss}",
        repr.name(),
    );
}

fn bench_fleet_snapshot(c: &mut Criterion) {
    if fleet_restore_timing::restore_timing_requested() {
        fleet_restore_timing::run_restore_timing_once();
        return;
    }
    if one_shot_requested() {
        run_snapshot_once();
        return;
    }
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    for arm in common::PROFILE_ARMS {
        common::assert_fleet_snapshot_round_trip(dir, arm.profile);
    }

    let mut group = c.benchmark_group("fleet_snapshot");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    for homes in [10usize, 100, 500] {
        for arm in common::PROFILE_ARMS {
            bench_size(&mut group, dir, homes, false, arm);
        }
    }
    group.finish();

    let mut report_group = c.benchmark_group("fleet_snapshot_memory_report");
    report_group.sample_size(10);
    report_group.warm_up_time(Duration::from_secs(1));
    report_group.measurement_time(Duration::from_secs(2));
    for arm in common::PROFILE_ARMS {
        bench_size(&mut report_group, dir, 100, true, arm);
    }
    report_group.finish();
}

criterion_group!(benches, bench_fleet_snapshot);
criterion_main!(benches);
