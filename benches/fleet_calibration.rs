//! Resident-memory calibration: one fresh process per cell, three
//! paired rounds with medians, and retained-slope summaries.
//!
//! `HARES_FLEET_CALIBRATE_MATRIX=1` makes the fleet bench spawn one fresh
//! `current_exe()` child per cell via `HARES_FLEET_CALIBRATE_CELL`, mirroring
//! the fleet-snapshot bench's one-shot mode. Each child runs exactly one
//! workload and prints one `fleet_calibrate_cell` line carrying its retained
//! RSS, `VmHWM`, build peak, snapshot/fold/result sizes, and shared-input
//! estimate. The parent runs three paired rounds and prints median lines and
//! per-series slopes. No wall-clock or RSS assertion is made anywhere.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use chrono::{DateTime, FixedOffset, TimeZone};
use hares_core::{DwellingBlueprint, DwellingConfig, DwellingSettings};
use hares_fleet::{Fleet, FleetReport, SteppableFleet};
use hares_input::{
    Frequency, InputSource, ParsedInputs, Selection, SimulationConfig, WeatherInput,
};

use crate::common;

#[path = "../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

static CALIBRATION_RAN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Archetype {
    Base,
    Kiva,
    MultiZone,
    Dst,
    Ev,
    Pv,
}

impl Archetype {
    fn label(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Kiva => "kiva",
            Self::MultiZone => "multi-zone",
            Self::Dst => "dst",
            Self::Ev => "ev",
            Self::Pv => "pv",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Workload {
    Resident,
    Streaming,
    SharedBaseline,
}

impl Workload {
    fn label(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::Streaming => "streaming",
            Self::SharedBaseline => "shared-baseline",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScheduleSharing {
    Shared,
    Heterogeneous,
}

impl ScheduleSharing {
    fn label(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Heterogeneous => "heterogeneous",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CalibrationCell {
    id: &'static str,
    archetype: Archetype,
    workload: Workload,
    homes: usize,
    duration_s: i64,
    time_res_s: i64,
    workers: usize,
    schedule: ScheduleSharing,
    chunk_size: usize,
    series: &'static str,
}

impl CalibrationCell {
    fn meta(&self) -> String {
        format!(
            "id={} archetype={} workload={} homes={} duration_s={} time_res_s={} workers={} schedule={} chunk_size={} series={}",
            self.id,
            self.archetype.label(),
            self.workload.label(),
            self.homes,
            self.duration_s,
            self.time_res_s,
            self.workers,
            self.schedule.label(),
            self.chunk_size,
            self.series,
        )
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the calibration constructor mirrors the measurement matrix dimensions"
)]
fn resident_series_cell(
    id: &'static str,
    archetype: Archetype,
    series: &'static str,
    homes: usize,
    duration_s: i64,
    time_res_s: i64,
    workers: usize,
    schedule: ScheduleSharing,
) -> CalibrationCell {
    CalibrationCell {
        id,
        archetype,
        workload: Workload::Resident,
        homes,
        duration_s,
        time_res_s,
        workers,
        schedule,
        chunk_size: 64,
        series,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the calibration constructor mirrors the measurement matrix dimensions"
)]
fn streaming_cell(
    id: &'static str,
    archetype: Archetype,
    series: &'static str,
    homes: usize,
    duration_s: i64,
    time_res_s: i64,
    workers: usize,
    schedule: ScheduleSharing,
) -> CalibrationCell {
    CalibrationCell {
        id,
        archetype,
        workload: Workload::Streaming,
        homes,
        duration_s,
        time_res_s,
        workers,
        schedule,
        chunk_size: 64,
        series,
    }
}

fn shared_baseline_cell(id: &'static str, archetype: Archetype) -> CalibrationCell {
    CalibrationCell {
        id,
        archetype,
        workload: Workload::SharedBaseline,
        homes: 1,
        duration_s: 86_400,
        time_res_s: 900,
        workers: 1,
        schedule: ScheduleSharing::Shared,
        chunk_size: 64,
        series: "shared-baseline",
    }
}

fn calibration_cells() -> Vec<CalibrationCell> {
    let base_series = "base-resident-daily-900s-shared-w8";
    let kiva_series = "kiva-resident-daily-900s-shared-w8";
    let multizone_series = "multizone-resident-daily-900s-shared-w8";
    let dst_series = "dst-resident-3day-900s-shared-w8";
    let ev_series = "ev-resident-daily-900s-shared-w8";
    let pv_series = "pv-resident-daily-900s-shared-w8";
    let mut cells = vec![
        resident_series_cell(
            "base-resident-1-daily-900s-shared-w8",
            Archetype::Base,
            base_series,
            1,
            86_400,
            900,
            8,
            ScheduleSharing::Shared,
        ),
        resident_series_cell(
            "base-resident-10-daily-900s-shared-w8",
            Archetype::Base,
            base_series,
            10,
            86_400,
            900,
            8,
            ScheduleSharing::Shared,
        ),
        resident_series_cell(
            "base-resident-100-daily-900s-shared-w8",
            Archetype::Base,
            base_series,
            100,
            86_400,
            900,
            8,
            ScheduleSharing::Shared,
        ),
        resident_series_cell(
            "base-resident-1000-daily-900s-shared-w8",
            Archetype::Base,
            base_series,
            1_000,
            86_400,
            900,
            8,
            ScheduleSharing::Shared,
        ),
        resident_series_cell(
            "base-resident-10-daily-900s-shared-w1",
            Archetype::Base,
            "",
            10,
            86_400,
            900,
            1,
            ScheduleSharing::Shared,
        ),
        resident_series_cell(
            "base-resident-10-daily-900s-shared-w4",
            Archetype::Base,
            "",
            10,
            86_400,
            900,
            4,
            ScheduleSharing::Shared,
        ),
    ];
    for (archetype, series, duration_s) in [
        (Archetype::Kiva, kiva_series, 86_400),
        (Archetype::MultiZone, multizone_series, 86_400),
        (Archetype::Dst, dst_series, 3 * 86_400),
        (Archetype::Ev, ev_series, 86_400),
        (Archetype::Pv, pv_series, 86_400),
    ] {
        cells.push(resident_series_cell(
            match archetype {
                Archetype::Kiva => "kiva-resident-10-daily-900s-shared-w8",
                Archetype::MultiZone => "multizone-resident-10-daily-900s-shared-w8",
                Archetype::Dst => "dst-resident-10-3day-900s-shared-w8",
                Archetype::Ev => "ev-resident-10-daily-900s-shared-w8",
                Archetype::Pv => "pv-resident-10-daily-900s-shared-w8",
                Archetype::Base => unreachable!(),
            },
            archetype,
            series,
            10,
            duration_s,
            900,
            8,
            ScheduleSharing::Shared,
        ));
        cells.push(resident_series_cell(
            match archetype {
                Archetype::Kiva => "kiva-resident-100-daily-900s-shared-w8",
                Archetype::MultiZone => "multizone-resident-100-daily-900s-shared-w8",
                Archetype::Dst => "dst-resident-100-3day-900s-shared-w8",
                Archetype::Ev => "ev-resident-100-daily-900s-shared-w8",
                Archetype::Pv => "pv-resident-100-daily-900s-shared-w8",
                Archetype::Base => unreachable!(),
            },
            archetype,
            series,
            100,
            duration_s,
            900,
            8,
            ScheduleSharing::Shared,
        ));
    }
    cells.extend([
        streaming_cell(
            "base-stream-100-daily-900s-shared-w4",
            Archetype::Base,
            "",
            100,
            86_400,
            900,
            4,
            ScheduleSharing::Shared,
        ),
        streaming_cell(
            "base-stream-100-daily-900s-hetero-w4",
            Archetype::Base,
            "",
            100,
            86_400,
            900,
            4,
            ScheduleSharing::Heterogeneous,
        ),
        streaming_cell(
            "base-stream-10-daily-60s-shared-w8",
            Archetype::Base,
            "",
            10,
            86_400,
            60,
            8,
            ScheduleSharing::Shared,
        ),
        streaming_cell(
            "base-stream-10-annual-900s-shared-w8",
            Archetype::Base,
            "",
            10,
            365 * 86_400,
            900,
            8,
            ScheduleSharing::Shared,
        ),
        streaming_cell(
            "base-stream-1-annual-60s-shared-w8",
            Archetype::Base,
            "",
            1,
            365 * 86_400,
            60,
            8,
            ScheduleSharing::Shared,
        ),
        streaming_cell(
            "base-stream-10000-daily-900s-shared-w8",
            Archetype::Base,
            "",
            10_000,
            86_400,
            900,
            8,
            ScheduleSharing::Shared,
        ),
    ]);
    for archetype in [
        Archetype::Base,
        Archetype::Kiva,
        Archetype::MultiZone,
        Archetype::Dst,
        Archetype::Ev,
        Archetype::Pv,
    ] {
        cells.push(shared_baseline_cell(
            match archetype {
                Archetype::Base => "shared-baseline-base",
                Archetype::Kiva => "shared-baseline-kiva",
                Archetype::MultiZone => "shared-baseline-multizone",
                Archetype::Dst => "shared-baseline-dst",
                Archetype::Ev => "shared-baseline-ev",
                Archetype::Pv => "shared-baseline-pv",
            },
            archetype,
        ));
    }
    cells
}

/// True when the matrix driver or one of its children is active.
pub fn calibration_mode() -> bool {
    std::env::var("HARES_FLEET_CALIBRATE_MATRIX").is_ok()
        || std::env::var("HARES_FLEET_CALIBRATE_CELL").is_ok()
}

/// Runs the requested calibration mode once for this process.
pub fn run_calibration_once() {
    if CALIBRATION_RAN.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Ok(cell_id) = std::env::var("HARES_FLEET_CALIBRATE_CELL") {
        let cell = calibration_cells()
            .into_iter()
            .find(|cell| cell.id == cell_id)
            .unwrap_or_else(|| panic!("unknown HARES_FLEET_CALIBRATE_CELL {cell_id:?}"));
        run_cell(&cell);
    } else {
        run_matrix();
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_start_for(archetype: Archetype) -> DateTime<FixedOffset> {
    let offset = FixedOffset::west_opt(7 * 3600).expect("UTC-7");
    match archetype {
        Archetype::Base | Archetype::Kiva => offset
            .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
            .single()
            .expect("valid synthetic fixture start"),
        Archetype::Dst => offset
            .with_ymd_and_hms(2023, 3, 11, 0, 0, 0)
            .single()
            .expect("valid DST start"),
        Archetype::MultiZone => offset
            .with_ymd_and_hms(2024, 1, 15, 0, 0, 0)
            .single()
            .expect("valid multi-zone start"),
        Archetype::Ev | Archetype::Pv => offset
            .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
            .single()
            .expect("valid parity start"),
    }
}

fn ev_building_xml() -> String {
    let xml = std::fs::read_to_string(
        repo_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("cz2a building reads");
    let ev_extension = r#"<Vehicles>
          <Vehicle>
            <SystemIdentifier id="Vehicle1"/>
            <VehicleType>
              <BatteryElectricVehicle>
                <Battery>
                  <NominalCapacity><Units>kWh</Units><Value>60</Value></NominalCapacity>
                </Battery>
                <ConnectedCharger idref="EVCharger1"/>
              </BatteryElectricVehicle>
            </VehicleType>
          </Vehicle>
        </Vehicles>
        <ElectricVehicleChargers>
          <ElectricVehicleCharger>
            <SystemIdentifier id="EVCharger1"/>
            <ChargingLevel>2</ChargingLevel>
            <ChargingPower>7200</ChargingPower>
          </ElectricVehicleCharger>
        </ElectricVehicleChargers>"#;
    let closing = "</Systems>";
    let index = xml.rfind(closing).expect("the cz2a fixture closes Systems");
    format!("{}{}{}", &xml[..index], ev_extension, &xml[index..])
}

fn simulation_config(archetype: Archetype, duration_s: i64, time_res_s: i64) -> SimulationConfig {
    let mut config = common::bench_simulation_config(
        common::FAST_ARM.profile,
        fixture_start_for(archetype),
        chrono::Duration::seconds(duration_s),
        chrono::Duration::seconds(time_res_s),
        Vec::new(),
        false,
        false,
    );
    config.reports.clear();
    config
}

fn build_configs(cell: &CalibrationCell, dir: &Path) -> Vec<DwellingConfig> {
    let mut configs = Vec::with_capacity(cell.homes);
    match cell.archetype {
        Archetype::Base | Archetype::Kiva | Archetype::Dst | Archetype::Ev | Archetype::Pv => {
            let root = repo_root();
            let hpxml = match cell.archetype {
                Archetype::Base => InputSource::Path(common::fixture_hpxml_path()),
                Archetype::Kiva => InputSource::Path(root.join(
                    "tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml",
                )),
                Archetype::Dst => InputSource::Path(
                    root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
                ),
                Archetype::Ev => InputSource::Text(ev_building_xml().into()),
                Archetype::Pv => {
                    InputSource::Path(root.join("tests/fixtures/parity/cz4a_pv_only/building.xml"))
                }
                Archetype::MultiZone => unreachable!("handled below"),
            };
            let weather = match cell.archetype {
                Archetype::Base | Archetype::Kiva => {
                    let weather_path = common::numbered_path(dir, "cal-weather", "epw");
                    common::write_weather_epw(&weather_path);
                    WeatherInput::Path(weather_path)
                }
                Archetype::Dst | Archetype::Ev | Archetype::Pv => {
                    WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw"))
                }
                Archetype::MultiZone => unreachable!("handled below"),
            };
            let days = ((cell.duration_s / 86_400).max(1)) as usize;
            let shared_schedule = match cell.archetype {
                Archetype::Base | Archetype::Kiva => {
                    let path = common::numbered_path(dir, "cal-schedule", "csv");
                    if cell.schedule == ScheduleSharing::Heterogeneous {
                        None
                    } else {
                        common::write_schedule_csv_days(&path, days, 0);
                        Some(path)
                    }
                }
                Archetype::Dst => {
                    Some(root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/schedule.csv"))
                }
                Archetype::Ev => {
                    Some(root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/schedule.csv"))
                }
                Archetype::Pv => Some(root.join("tests/fixtures/parity/cz4a_pv_only/schedule.csv")),
                Archetype::MultiZone => unreachable!("handled below"),
            };
            for idx in 0..cell.homes {
                let schedule = match (&shared_schedule, cell.schedule) {
                    (Some(path), _) => Some(InputSource::Path(path.clone())),
                    (None, ScheduleSharing::Heterogeneous) => {
                        let path =
                            common::numbered_path(dir, &format!("cal-schedule-{idx}"), "csv");
                        common::write_schedule_csv_days(&path, days, idx);
                        Some(InputSource::Path(path))
                    }
                    (None, ScheduleSharing::Shared) => unreachable!("shared path always written"),
                };
                configs.push(DwellingConfig {
                    hpxml: hpxml.clone(),
                    schedule,
                    weather: weather.clone(),
                    defaults: hares_input::DefaultsSource::directory(common::repo_defaults_path()),
                    settings: DwellingSettings::new(
                        simulation_config(cell.archetype, cell.duration_s, cell.time_res_s),
                        None,
                        idx as i64 + 1,
                        None,
                    ),
                    zone_manifest: None,
                });
            }
        }
        Archetype::MultiZone => {
            let steps = (cell.duration_s / cell.time_res_s.max(1)).max(1) as usize;
            let mut template = multizone_fixture::multizone_config(steps, false, Vec::new());
            template.settings.sim_config.start_time = fixture_start_for(Archetype::MultiZone);
            template.settings.sim_config.duration = chrono::Duration::seconds(cell.duration_s);
            template.settings.sim_config.time_res = chrono::Duration::seconds(cell.time_res_s);
            template.settings.sim_config.reports.clear();
            for idx in 0..cell.homes {
                let mut config = template.clone();
                config.settings.bldg_id = idx as i64 + 1;
                configs.push(config);
            }
        }
    }
    configs
}

fn report_for_streaming() -> FleetReport {
    FleetReport {
        selection: Selection::Verbosity(0),
        frequency: Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "none".to_string(), |v| v.to_string())
}

fn memory_bytes_of_blueprint(config: &DwellingConfig) -> usize {
    let mut inputs = ParsedInputs::parse(
        &config.hpxml,
        config.schedule.as_ref(),
        &config.weather,
        &config.defaults,
        None,
    )
    .expect("calibration inputs parse");
    if let Some(manifest_source) = &config.zone_manifest {
        let manifest = hares_input::parse_zone_manifest(manifest_source, "<zone_manifest>")
            .expect("the calibration manifest parses");
        inputs = inputs
            .with_zone_manifest(&manifest)
            .expect("the calibration manifest applies");
    }
    inputs.estimated_memory_bytes()
}

fn run_cell(cell: &CalibrationCell) {
    let temp = tempfile::tempdir().expect("calibration temp dir");
    let dir = temp.path();
    let before_memory = hares_types::process_memory();
    let configs = build_configs(cell, dir);
    let shared_template = configs.first().cloned();

    match cell.workload {
        Workload::SharedBaseline => {
            let template = configs
                .first()
                .expect("a shared baseline cell carries one config")
                .clone();
            let started = Instant::now();
            let blueprint =
                DwellingBlueprint::from_config(template.clone()).expect("blueprint builds");
            let wall_ms = started.elapsed().as_millis() as u64;
            let parsed_estimate = memory_bytes_of_blueprint(&template);
            let shared_estimate_bytes =
                (blueprint.estimated_shared_memory_bytes()).max(parsed_estimate) as u64;
            std::hint::black_box(&blueprint);
            let end_memory = hares_types::process_memory();
            print_cell_line(
                cell,
                before_memory,
                end_memory,
                end_memory.rss_bytes,
                None,
                wall_ms,
                0,
                0,
                0,
                shared_estimate_bytes,
            );
        }
        Workload::Resident => {
            let started = Instant::now();
            let (mut fleet, errors) =
                SteppableFleet::from_configs(configs, cell.workers).expect("resident fleet builds");
            assert!(
                errors.is_empty(),
                "resident calibration cell {} has build errors: {errors:?}",
                cell.id
            );
            let wall_ms = started.elapsed().as_millis() as u64;
            let after_build = hares_types::process_memory();
            let retained_rss_bytes = after_build.rss_bytes;
            let build_peak_bytes = after_build.peak_rss_bytes;
            let snapshot = fleet
                .snapshot_state(None)
                .expect("resident calibration fleet snapshots");
            let snapshot_bytes = snapshot.len() as u64;
            drop(snapshot);
            std::hint::black_box(&fleet);
            let end_memory = hares_types::process_memory();
            let shared_estimate_bytes = shared_template
                .as_ref()
                .map_or(0, |config| memory_bytes_of_blueprint(config) as u64);
            print_cell_line(
                cell,
                before_memory,
                end_memory,
                retained_rss_bytes,
                build_peak_bytes,
                wall_ms,
                snapshot_bytes,
                0,
                0,
                shared_estimate_bytes,
            );
        }
        Workload::Streaming => {
            let fleet = Fleet::from_buildings(configs).expect("streaming fleet constructs");
            let started = Instant::now();
            let result = fleet
                .simulate(
                    &report_for_streaming(),
                    cell.workers,
                    NonZeroUsize::new(cell.chunk_size).expect("chunk size is positive"),
                )
                .expect("streaming calibration simulate runs");
            let wall_ms = started.elapsed().as_millis() as u64;
            let homes_table = result.homes_table();
            let fold_bytes = (result.aggregate.get_array_memory_size()
                + result.covered_weight.get_array_memory_size())
                as u64;
            let homes_rows =
                result.homes.capacity() * std::mem::size_of::<hares_fleet::HomeResult>();
            let reason_bytes: usize = result
                .homes
                .iter()
                .map(|home| {
                    home.reason.as_ref().map_or(0, |reason| {
                        reason.capacity() + std::mem::size_of::<String>()
                    })
                })
                .sum();
            let result_bytes = (fold_bytes as usize
                + homes_table.get_array_memory_size()
                + homes_rows
                + reason_bytes) as u64;
            std::hint::black_box(&result);
            let end_memory = hares_types::process_memory();
            let shared_estimate_bytes = shared_template
                .as_ref()
                .map_or(0, |config| memory_bytes_of_blueprint(config) as u64);
            print_cell_line(
                cell,
                before_memory,
                end_memory,
                end_memory.rss_bytes,
                None,
                wall_ms,
                0,
                fold_bytes,
                result_bytes,
                shared_estimate_bytes,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn print_cell_line(
    cell: &CalibrationCell,
    before: hares_types::ProcessMemory,
    end: hares_types::ProcessMemory,
    retained_rss: Option<u64>,
    build_peak: Option<u64>,
    wall_ms: u64,
    snapshot_bytes: u64,
    fold_bytes: u64,
    result_bytes: u64,
    shared_estimate_bytes: u64,
) {
    println!(
        "fleet_calibrate_cell {} rss_before_bytes={} retained_rss_bytes={} build_peak_bytes={} peak_rss_bytes={} wall_ms={} snapshot_bytes={} fold_bytes={} result_bytes={} shared_estimate_bytes={}",
        cell.meta(),
        opt_u64(before.rss_bytes),
        opt_u64(retained_rss),
        opt_u64(build_peak),
        opt_u64(end.peak_rss_bytes),
        wall_ms,
        snapshot_bytes,
        fold_bytes,
        result_bytes,
        shared_estimate_bytes,
    );
}

fn parse_cell_line(line: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for token in line.split_whitespace().skip(1) {
        if let Some((key, value)) = token.split_once('=') {
            values.insert(key.to_string(), value.to_string());
        }
    }
    values
}

fn median_u64(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[values.len() / 2])
}

fn parse_u64_field(values: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    values.get(key).and_then(|value| value.parse::<u64>().ok())
}

fn run_matrix() {
    let cells = calibration_cells();
    let exe = std::env::current_exe().expect("the bench binary's path");
    let mut rounds: Vec<BTreeMap<String, BTreeMap<String, String>>> = Vec::new();
    for round in 0..3 {
        let mut round_values = BTreeMap::new();
        for cell in &cells {
            let output = std::process::Command::new(&exe)
                .env_remove("HARES_FLEET_CALIBRATE_MATRIX")
                .env_remove("HARES_FLEET_FOLD_ONCE")
                .env_remove("HARES_FLEET_SNAPSHOT_ONCE")
                .env("HARES_FLEET_CALIBRATE_CELL", cell.id)
                .output()
                .unwrap_or_else(|err| panic!("round {round} cell {} starts: {err}", cell.id));
            if !output.status.success() {
                panic!(
                    "round {round} cell {} exits {}: stdout={} stderr={}",
                    cell.id,
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let line = stdout
                .lines()
                .find(|line| line.starts_with("fleet_calibrate_cell "))
                .unwrap_or_else(|| {
                    panic!(
                        "round {round} cell {} printed no fleet_calibrate_cell line: {stdout}",
                        cell.id
                    )
                });
            round_values.insert(cell.id.to_string(), parse_cell_line(line));
        }
        rounds.push(round_values);
    }

    let numeric_keys = [
        "homes",
        "duration_s",
        "time_res_s",
        "workers",
        "rss_before_bytes",
        "retained_rss_bytes",
        "build_peak_bytes",
        "peak_rss_bytes",
        "wall_ms",
        "snapshot_bytes",
        "fold_bytes",
        "result_bytes",
        "shared_estimate_bytes",
    ];
    let mut medians: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for cell in &cells {
        let mut fields: BTreeMap<String, u64> = BTreeMap::new();
        for key in numeric_keys {
            let mut values: Vec<u64> = rounds
                .iter()
                .filter_map(|round| round.get(cell.id))
                .filter_map(|values| parse_u64_field(values, key))
                .collect();
            if let Some(median) = median_u64(&mut values) {
                fields.insert(key.to_string(), median);
            }
        }
        let rendered = fields
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "homes" | "duration_s" | "time_res_s" | "workers"
                )
            })
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(" ");
        println!("fleet_calibrate_median {} {}", cell.meta(), rendered);
        medians.insert(cell.id.to_string(), fields);
    }

    // Per-series retained slope from the median retained RSS at each size.
    let mut series_points: BTreeMap<&str, Vec<(usize, u64)>> = BTreeMap::new();
    for cell in &cells {
        if cell.series.is_empty() {
            continue;
        }
        let Some(homes) = medians
            .get(cell.id)
            .and_then(|fields| fields.get("homes"))
            .copied()
        else {
            continue;
        };
        let Some(rss) = medians
            .get(cell.id)
            .and_then(|fields| fields.get("retained_rss_bytes"))
            .copied()
        else {
            continue;
        };
        series_points
            .entry(cell.series)
            .or_default()
            .push((homes as usize, rss));
    }
    for (series, mut points) in series_points {
        points.sort_by_key(|(homes, _)| *homes);
        points.dedup_by_key(|(homes, _)| *homes);
        for pair in points.windows(2) {
            let (from_homes, from_rss) = pair[0];
            let (to_homes, to_rss) = pair[1];
            if to_homes <= from_homes {
                continue;
            }
            let slope =
                (to_rss as i128 - from_rss as i128) / (to_homes as i128 - from_homes as i128);
            println!(
                "fleet_calibrate_slope series={series} from_homes={from_homes} to_homes={to_homes} bytes_per_home={slope}"
            );
        }
    }
}
