//! Self-contained profiling and measurement harness for the full dwelling step loop.
//!
//! Native profilers (perf, py-spy --native) need kernel PMUs or ptrace, neither of which
//! is reliably available (WSL2, containers). This example uses the engine's own
//! `profiling` feature for the phase profile, and the same harness doubles as the
//! fresh-process measurement child for paired physics-profile campaigns:
//!
//! ```text
//! profile_sim profile --profile accurate --days 45 --time-res 900 --reps 3
//! profile_sim measure --profile fast --hpxml HOME.xml --schedule S.csv --weather W.csv \
//!     --duration-s 2592000 --time-res-s 900 --warmup disabled
//! profile_sim fleet --profile accurate --spec fleet.json
//! profile_sim retained --profile fast --homes 64
//! profile_sim allocations --profile fast --steps 100
//! profile_sim checkpoint --profile accurate --prefix-steps 96 --reps 5
//! ```
//!
//! `profile` prints the per-phase means and needs `--features profiling`; `allocations`
//! also needs that feature because it installs the workspace counting allocator. The
//! `measure`, `fleet`, `retained`, and `checkpoint` modes print one JSON object to stdout
//! and work in a plain `--release` build, so timing modes never pay the counting
//! allocator's per-allocation cost.
//!
//! The profiling feature charges the step a monotonic clock read at each phase boundary
//! (plus the step's entry and return) and the per-actor span bookkeeping, and reads the
//! process high-water mark once when the summary is taken. The phases partition every
//! completed step exactly, so use their shares relative to each other, and re-baseline
//! absolute times against a non-profiling build before quoting one.

#[cfg(feature = "profiling")]
#[global_allocator]
static ALLOCATOR: hares_types::alloc_count::CountingAllocator =
    hares_types::alloc_count::CountingAllocator;

use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Instant;

use chrono::DateTime;
use hares_core::{
    Dwelling, DwellingCheckpoint, DwellingConfig, DwellingSettings, SimulationConfig,
};
use hares_fleet::{Alignment, Fleet, FleetReport};
use hares_input::{
    DefaultsSource, Frequency, HealthPolicy, InputSource, PhysicsProfile, Selection, WeatherInput,
};
use serde::Deserialize;
use serde_json::{Value, json};

struct Cli {
    mode: String,
    options: BTreeMap<String, String>,
}

fn parse_cli() -> Result<Cli, String> {
    let mut args = std::env::args().skip(1);
    let Some(first) = args.next() else {
        return Ok(Cli {
            mode: "profile".to_string(),
            options: BTreeMap::new(),
        });
    };
    if first.starts_with("--") {
        return Err(format!(
            "a mode is required before options; got {first:?} (modes: profile, measure, fleet, retained, allocations, checkpoint)"
        ));
    }
    let mut options = BTreeMap::new();
    while let Some(key) = args.next() {
        let Some(name) = key.strip_prefix("--") else {
            return Err(format!("expected an option starting with --, got {key:?}"));
        };
        if name.is_empty() {
            return Err("empty option name".to_string());
        }
        let value = args
            .next()
            .ok_or_else(|| format!("option --{name} needs a value"))?;
        if options.insert(name.to_string(), value).is_some() {
            return Err(format!("option --{name} was given more than once"));
        }
    }
    Ok(Cli {
        mode: first,
        options,
    })
}

impl Cli {
    fn allow_only(&self, allowed: &[&str]) -> Result<(), String> {
        for key in self.options.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(format!(
                    "unknown option --{key} for mode {:?}; allowed: {}",
                    self.mode,
                    allowed
                        .iter()
                        .map(|name| format!("--{name}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        Ok(())
    }

    fn required(&self, key: &str) -> Result<&str, String> {
        self.options
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| format!("mode {:?} requires --{key}", self.mode))
    }

    fn optional(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }

    fn parse_u64(&self, key: &str, default: Option<u64>) -> Result<Option<u64>, String> {
        match self.optional(key) {
            Some(raw) => raw
                .parse::<u64>()
                .map(Some)
                .map_err(|err| format!("--{key} must be an unsigned integer, got {raw:?}: {err}")),
            None => Ok(default),
        }
    }

    fn parse_i64(&self, key: &str, default: Option<i64>) -> Result<Option<i64>, String> {
        match self.optional(key) {
            Some(raw) => raw
                .parse::<i64>()
                .map(Some)
                .map_err(|err| format!("--{key} must be an integer, got {raw:?}: {err}")),
            None => Ok(default),
        }
    }
}

fn repo_root() -> PathBuf {
    // crates/hares-core -> crates -> repo root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory")
        .parent()
        .expect("repository root")
        .to_path_buf()
}

fn default_fixture_dir() -> PathBuf {
    repo_root().join("tests/fixtures/resstock/2025.1/bldg0000007")
}

fn default_weather() -> PathBuf {
    repo_root().join("tests/fixtures/resstock/2025.1/weather/G0100590_2018.csv")
}

fn default_defaults() -> PathBuf {
    repo_root().join("python/hares/defaults")
}

fn read_vm_kb(field: &str) -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let prefix = format!("{field}:");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            let value = rest.trim().trim_end_matches(" kB").trim();
            return value.parse().ok();
        }
    }
    None
}

fn peak_rss_kb() -> Option<u64> {
    read_vm_kb("VmHWM")
}

fn current_rss_kb() -> Option<u64> {
    read_vm_kb("VmRSS")
}

#[derive(Clone, Copy)]
enum WarmupChoice {
    Disabled,
    Default,
    Converge(u32),
}

fn parse_warmup(
    value: Option<&str>,
    max_days: Option<u64>,
    default: WarmupChoice,
) -> Result<WarmupChoice, String> {
    let choice = match value {
        None => default,
        Some("disabled") => WarmupChoice::Disabled,
        Some("default") => WarmupChoice::Default,
        Some("converge") => WarmupChoice::Converge(max_days.unwrap_or(25) as u32),
        Some(other) => {
            return Err(format!(
                "warmup must be one of disabled, default, converge; got {other:?}"
            ));
        }
    };
    if matches!(value, Some("disabled" | "default")) && max_days.is_some() {
        return Err("--warmup-max-days requires --warmup converge".to_string());
    }
    Ok(choice)
}

struct HomeOptions {
    profile: PhysicsProfile,
    hpxml: PathBuf,
    schedule: Option<PathBuf>,
    weather: PathBuf,
    defaults: PathBuf,
    bldg_id: i64,
    start_time: String,
    duration_s: i64,
    time_res_s: i64,
    warmup: WarmupChoice,
    weather_year: Option<String>,
    civil_timezone: Option<String>,
}

const HOME_OPTION_KEYS: &[&str] = &[
    "profile",
    "hpxml",
    "schedule",
    "weather",
    "defaults",
    "bldg-id",
    "start-time",
    "duration-s",
    "time-res-s",
    "warmup",
    "warmup-max-days",
    "weather-year",
    "civil-timezone",
];

fn parse_home_options(
    cli: &Cli,
    defaults: PathBuf,
    default_warmup: WarmupChoice,
) -> Result<HomeOptions, String> {
    let fixture_dir = default_fixture_dir();
    let hpxml = cli
        .optional("hpxml")
        .map(PathBuf::from)
        .unwrap_or_else(|| fixture_dir.join("home.xml"));
    let schedule = cli
        .optional("schedule")
        .map(PathBuf::from)
        .or_else(|| Some(fixture_dir.join("in.schedules.csv")));
    let weather = cli
        .optional("weather")
        .map(PathBuf::from)
        .unwrap_or_else(default_weather);
    let warmup_max_days = cli.parse_u64("warmup-max-days", None)?;
    Ok(HomeOptions {
        profile: parse_profile(cli.required("profile")?)?,
        hpxml,
        schedule,
        weather,
        defaults,
        bldg_id: cli.parse_i64("bldg-id", Some(1))?.expect("default"),
        start_time: cli
            .optional("start-time")
            .unwrap_or("2018-01-01T00:00:00-07:00")
            .to_string(),
        duration_s: cli
            .parse_i64("duration-s", Some(30 * 86_400))?
            .expect("default"),
        time_res_s: cli.parse_i64("time-res-s", Some(900))?.expect("default"),
        warmup: parse_warmup(cli.optional("warmup"), warmup_max_days, default_warmup)?,
        weather_year: cli.optional("weather-year").map(str::to_string),
        civil_timezone: cli.optional("civil-timezone").map(str::to_string),
    })
}

impl HomeOptions {
    fn with_bldg_id(&self, bldg_id: i64) -> HomeOptions {
        HomeOptions {
            profile: self.profile,
            hpxml: self.hpxml.clone(),
            schedule: self.schedule.clone(),
            weather: self.weather.clone(),
            defaults: self.defaults.clone(),
            bldg_id,
            start_time: self.start_time.clone(),
            duration_s: self.duration_s,
            time_res_s: self.time_res_s,
            warmup: self.warmup,
            weather_year: self.weather_year.clone(),
            civil_timezone: self.civil_timezone.clone(),
        }
    }

    fn build_config(&self) -> Result<DwellingConfig, String> {
        if self.duration_s <= 0 || self.time_res_s <= 0 {
            return Err(format!(
                "duration-s ({}) and time-res-s ({}) must be positive",
                self.duration_s, self.time_res_s
            ));
        }
        let start = DateTime::parse_from_rfc3339(&self.start_time)
            .map_err(|err| format!("start-time {:?} is not RFC3339: {err}", self.start_time))?;
        let mut toml = format!(
            "start_time = \"{}\"\nduration = {}\ntime_res = {}\nmaster_seed = 0\nphysics_profile = \"{}\"\n",
            start.to_rfc3339(),
            self.duration_s,
            self.time_res_s,
            self.profile.as_str(),
        );
        if let Some(weather_year) = &self.weather_year {
            toml.push_str(&format!("weather_year = \"{weather_year}\"\n"));
        }
        if let Some(zone) = &self.civil_timezone {
            toml.push_str(&format!("civil_timezone = \"{zone}\"\n"));
        }
        match self.warmup {
            WarmupChoice::Disabled => toml.push_str("warmup = \"disabled\"\n"),
            WarmupChoice::Default => {}
            WarmupChoice::Converge(max_days) => {
                toml.push_str(&format!("[warmup]\nmax_days = {max_days}\n"));
            }
        }
        let sim = SimulationConfig::from_toml(&toml)
            .map_err(|err| format!("simulation config from TOML failed: {err}"))?;
        if sim.physics_profile != self.profile {
            return Err(format!(
                "parsed physics profile {} did not match requested {}",
                sim.physics_profile, self.profile
            ));
        }
        Ok(DwellingConfig {
            hpxml: InputSource::Path(self.hpxml.clone()),
            schedule: self
                .schedule
                .as_ref()
                .map(|path| InputSource::Path(path.clone())),
            weather: WeatherInput::Path(self.weather.clone()),
            defaults: DefaultsSource::directory(self.defaults.clone()),
            settings: DwellingSettings::new(sim, None, self.bldg_id, None),
            zone_manifest: None,
        })
    }
}

fn parse_profile(raw: &str) -> Result<PhysicsProfile, String> {
    raw.parse::<PhysicsProfile>()
        .map_err(|err| format!("unknown physics profile {raw:?}: {err}"))
}

fn assert_resolved_profile(
    dwelling: &Dwelling,
    requested: PhysicsProfile,
    context: &str,
) -> Result<&'static str, String> {
    let actual = dwelling.resolved_model().physics.profile.as_str();
    if actual != requested.as_str() {
        return Err(format!(
            "resolved physics profile mismatch for {context}: requested {:?}, got {actual:?}",
            requested.as_str()
        ));
    }
    Ok(actual)
}

#[derive(Debug, Deserialize)]
struct FleetSpec {
    homes: Vec<FleetHomeSpec>,
    #[serde(default)]
    chunk_size: Option<usize>,
    #[serde(default)]
    threads: Option<usize>,
    #[serde(default)]
    report_frequency: Option<String>,
    #[serde(default)]
    alignment: Option<String>,
    #[serde(default)]
    defaults: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct FleetHomeSpec {
    hpxml: PathBuf,
    #[serde(default)]
    schedule: Option<PathBuf>,
    weather: PathBuf,
    bldg_id: i64,
    start_time: String,
    duration_s: i64,
    time_res_s: i64,
    #[serde(default)]
    warmup: Option<String>,
    #[serde(default)]
    warmup_max_days: Option<u32>,
    #[serde(default)]
    weather_year: Option<String>,
    #[serde(default)]
    civil_timezone: Option<String>,
}

fn parse_frequency(raw: Option<&str>) -> Result<Frequency, String> {
    match raw {
        None | Some("hourly") => Ok(Frequency::Hourly),
        Some("daily") => Ok(Frequency::Daily),
        Some("monthly") => Ok(Frequency::Monthly),
        Some("annual") => Ok(Frequency::Annual),
        Some(other) => Err(format!(
            "report-frequency must be hourly, daily, monthly, or annual; got {other:?}"
        )),
    }
}

fn run_measure(cli: &Cli) -> Result<Value, String> {
    cli.allow_only(HOME_OPTION_KEYS)?;
    let options = parse_home_options(cli, default_defaults(), WarmupChoice::Disabled)?;
    let config = options.build_config()?;
    let built_started = Instant::now();
    let mut dwelling = Dwelling::from_config(config)
        .map_err(|err| format!("dwelling construction failed: {err}"))?;
    let resolved_profile = assert_resolved_profile(&dwelling, options.profile, "measure")?;
    let construction_s = built_started.elapsed().as_secs_f64();
    let steps = dwelling.clock.total_steps();

    let runtime_started = Instant::now();
    dwelling
        .simulate()
        .map_err(|err| format!("dwelling simulate failed: {err}"))?;
    let runtime_s = runtime_started.elapsed().as_secs_f64();

    Ok(json!({
        "mode": "measure",
        "profile": resolved_profile,
        "homes": 1,
        "steps": steps,
        "duration_s": options.duration_s,
        "time_res_s": options.time_res_s,
        "construction_s": construction_s,
        "runtime_s": runtime_s,
        "total_s": construction_s + runtime_s,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn run_fleet(cli: &Cli) -> Result<Value, String> {
    cli.allow_only(&[
        "profile",
        "spec",
        "threads",
        "chunk-size",
        "report-frequency",
        "alignment",
    ])?;
    let profile = parse_profile(cli.required("profile")?)?;
    let spec_path = PathBuf::from(cli.required("spec")?);
    let raw = fs::read_to_string(&spec_path)
        .map_err(|err| format!("fleet spec {} reads: {err}", spec_path.display()))?;
    let spec: FleetSpec = serde_json::from_str(&raw)
        .map_err(|err| format!("fleet spec {} parses: {err}", spec_path.display()))?;
    if spec.homes.is_empty() {
        return Err("fleet spec must name at least one home".to_string());
    }
    let defaults = spec.defaults.unwrap_or_else(default_defaults);
    let mut configs = Vec::with_capacity(spec.homes.len());
    for home in &spec.homes {
        let warmup = parse_warmup(
            home.warmup.as_deref(),
            home.warmup_max_days.map(u64::from),
            WarmupChoice::Disabled,
        )?;
        let options = HomeOptions {
            profile,
            hpxml: home.hpxml.clone(),
            schedule: home.schedule.clone(),
            weather: home.weather.clone(),
            defaults: defaults.clone(),
            bldg_id: home.bldg_id,
            start_time: home.start_time.clone(),
            duration_s: home.duration_s,
            time_res_s: home.time_res_s,
            warmup,
            weather_year: home.weather_year.clone(),
            civil_timezone: home.civil_timezone.clone(),
        };
        configs.push(options.build_config()?);
    }
    let chunk_size = match cli.parse_u64("chunk-size", None)? {
        Some(value) => value,
        None => spec.chunk_size.unwrap_or(64) as u64,
    };
    let chunk = NonZeroUsize::new(chunk_size as usize)
        .ok_or_else(|| "chunk-size must be positive".to_string())?;
    let threads = match cli.parse_u64("threads", None)? {
        Some(value) => value as usize,
        None => spec.threads.unwrap_or(8),
    };
    let frequency = parse_frequency(
        cli.optional("report-frequency")
            .or(spec.report_frequency.as_deref()),
    )?;
    let report = FleetReport {
        selection: Selection::Verbosity(0),
        frequency,
        health_policy: HealthPolicy::default(),
    };
    let alignment = match cli.optional("alignment").or(spec.alignment.as_deref()) {
        None => None,
        Some("local_clock") => Some(Alignment::LocalClock),
        Some(other) => {
            return Err(format!("alignment must be local_clock; got {other:?}"));
        }
    };

    let probe = Dwelling::from_config(
        configs
            .first()
            .ok_or_else(|| "fleet spec must name at least one home".to_string())?
            .clone(),
    )
    .map_err(|err| format!("fleet probe dwelling construction failed: {err}"))?;
    let resolved_profile = assert_resolved_profile(&probe, profile, "fleet probe")?;
    drop(probe);

    let build_started = Instant::now();
    let fleet =
        Fleet::from_buildings(configs).map_err(|err| format!("fleet build failed: {err}"))?;
    let fleet = match alignment {
        Some(alignment) => fleet.with_alignment(alignment),
        None => fleet,
    };
    let construction_s = build_started.elapsed().as_secs_f64();
    let homes = fleet.len();

    let runtime_started = Instant::now();
    let result = fleet
        .simulate(&report, threads, chunk)
        .map_err(|err| format!("fleet simulate failed: {err}"))?;
    let runtime_s = runtime_started.elapsed().as_secs_f64();
    let folded_homes = result
        .homes
        .iter()
        .filter(|home| home.status == hares_fleet::HomeStatus::Ok)
        .count();
    if folded_homes != homes {
        return Err(format!(
            "fleet simulation completed {folded_homes} of {homes} homes"
        ));
    }

    Ok(json!({
        "mode": "fleet",
        "profile": resolved_profile,
        "homes": homes,
        "folded_homes": folded_homes,
        "threads": threads,
        "chunk_size": chunk_size,
        "report_frequency": format!("{frequency:?}").to_lowercase(),
        "construction_s": construction_s,
        "runtime_s": runtime_s,
        "total_s": construction_s + runtime_s,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn run_retained(cli: &Cli) -> Result<Value, String> {
    cli.allow_only(&[HOME_OPTION_KEYS, &["homes"]].concat())?;
    let homes = cli.parse_u64("homes", Some(64))?.expect("default").max(1) as usize;
    let options = parse_home_options(cli, default_defaults(), WarmupChoice::Disabled)?;
    let baseline_rss_kb = current_rss_kb();
    let started = Instant::now();
    let mut dwellings = Vec::with_capacity(homes);
    let mut resolved_profile: Option<&'static str> = None;
    for index in 0..homes {
        let config = options.with_bldg_id(index as i64 + 1).build_config()?;
        let dwelling = Dwelling::from_config(config)
            .map_err(|err| format!("retained dwelling {index} construction failed: {err}"))?;
        let resolved = assert_resolved_profile(
            &dwelling,
            options.profile,
            &format!("retained dwelling {index}"),
        )?;
        if resolved_profile.is_none() {
            resolved_profile = Some(resolved);
        }
        dwellings.push(dwelling);
    }
    let resolved_profile = resolved_profile.ok_or_else(|| "no retained dwellings".to_string())?;
    let build_s = started.elapsed().as_secs_f64();
    let rss_kb = current_rss_kb();
    let peak_kb = peak_rss_kb();
    let per_dwelling_kb = match (rss_kb, baseline_rss_kb) {
        (Some(after), Some(before)) if after >= before => (after - before) as f64 / homes as f64,
        _ => {
            return Err(format!(
                "retained memory measurement unavailable: baseline VmRSS={baseline_rss_kb:?} kB, after VmRSS={rss_kb:?} kB"
            ));
        }
    };
    let retained_homes = dwellings.len();
    drop(dwellings);

    Ok(json!({
        "mode": "retained",
        "profile": resolved_profile,
        "homes": retained_homes,
        "build_s": build_s,
        "baseline_rss_kb": baseline_rss_kb,
        "rss_kb": rss_kb,
        "peak_rss_kb": peak_kb,
        "per_dwelling_retained_kb": per_dwelling_kb,
        "per_1000_live_homes_retained_gib": per_dwelling_kb * 1000.0 / (1024.0 * 1024.0),
    }))
}

#[cfg(feature = "profiling")]
fn run_allocations(cli: &Cli) -> Result<Value, String> {
    use hares_core::StepResult;
    use hares_types::alloc_count::{thread_alloc_bytes, thread_allocations};

    cli.allow_only(&[HOME_OPTION_KEYS, &["steps", "settle-steps"]].concat())?;
    let steps = cli.parse_u64("steps", Some(100))?.expect("default");
    let settle_steps = cli.parse_u64("settle-steps", Some(4))?.expect("default");
    if steps == 0 {
        return Err("--steps must be positive".to_string());
    }
    let options = parse_home_options(cli, default_defaults(), WarmupChoice::Disabled)?;
    let config = options.build_config()?;
    let mut dwelling = Dwelling::from_config(config)
        .map_err(|err| format!("allocations dwelling construction failed: {err}"))?;
    let resolved_profile = assert_resolved_profile(&dwelling, options.profile, "allocations")?;
    let mut out = StepResult::default();
    for _ in 0..settle_steps {
        dwelling
            .step_into(&mut out)
            .map_err(|err| format!("allocations settle step failed: {err}"))?;
    }
    let before_allocs =
        thread_allocations().ok_or_else(|| "counting allocator is not installed".to_string())?;
    let before_bytes = thread_alloc_bytes()
        .ok_or_else(|| "counting allocator byte counter is not installed".to_string())?;
    for _ in 0..steps {
        dwelling
            .step_into(&mut out)
            .map_err(|err| format!("allocations measured step failed: {err}"))?;
    }
    let after_allocs =
        thread_allocations().ok_or_else(|| "counting allocator is not installed".to_string())?;
    let after_bytes = thread_alloc_bytes()
        .ok_or_else(|| "counting allocator byte counter is not installed".to_string())?;
    std::hint::black_box(&out);
    let alloc_calls = after_allocs - before_allocs;
    let alloc_bytes = after_bytes - before_bytes;

    Ok(json!({
        "mode": "allocations",
        "profile": resolved_profile,
        "steps": steps,
        "settle_steps": settle_steps,
        "allocation_calls": alloc_calls,
        "allocation_calls_per_step": alloc_calls as f64 / steps as f64,
        "allocation_bytes_delta": alloc_bytes,
        "allocation_bytes_per_step": alloc_bytes as f64 / steps as f64,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

#[cfg(not(feature = "profiling"))]
fn run_allocations(_cli: &Cli) -> Result<Value, String> {
    Err("allocations mode requires building with --features profiling".to_string())
}

fn run_checkpoint(cli: &Cli) -> Result<Value, String> {
    cli.allow_only(&[HOME_OPTION_KEYS, &["prefix-steps", "reps"]].concat())?;
    let prefix_steps = cli.parse_u64("prefix-steps", Some(96))?.expect("default");
    let reps = cli.parse_u64("reps", Some(5))?.expect("default").max(1);
    let options = parse_home_options(cli, default_defaults(), WarmupChoice::Disabled)?;
    let config = options.build_config()?;
    let mut source = Dwelling::from_config(config.clone())
        .map_err(|err| format!("checkpoint source construction failed: {err}"))?;
    let resolved_profile = assert_resolved_profile(&source, options.profile, "checkpoint source")?;
    let mut out = hares_core::StepResult::default();
    for _ in 0..prefix_steps {
        source
            .step_into(&mut out)
            .map_err(|err| format!("checkpoint prefix step failed: {err}"))?;
    }
    let save_started = Instant::now();
    let checkpoint = source
        .save_checkpoint()
        .map_err(|err| format!("checkpoint save failed: {err}"))?;
    let bytes = checkpoint
        .to_json_bytes()
        .map_err(|err| format!("checkpoint serialization failed: {err}"))?;
    let save_s = save_started.elapsed().as_secs_f64();
    let postcard_bytes = checkpoint
        .to_postcard_payload()
        .map_err(|err| format!("checkpoint postcard serialization failed: {err}"))?
        .len();
    let deserialize_started = Instant::now();
    let parsed = DwellingCheckpoint::deserialize_gated(&bytes)
        .map_err(|err| format!("checkpoint deserialization failed: {err}"))?;
    let deserialize_s = deserialize_started.elapsed().as_secs_f64();
    let mut target = Dwelling::from_config(config)
        .map_err(|err| format!("checkpoint target construction failed: {err}"))?;
    assert_resolved_profile(&target, options.profile, "checkpoint target")?;
    target
        .load_checkpoint(parsed)
        .map_err(|err| format!("checkpoint target restore failed: {err}"))?;
    let mut restore_samples_s = Vec::with_capacity(reps as usize);
    for _ in 0..reps {
        let parsed = DwellingCheckpoint::deserialize_gated(&bytes)
            .map_err(|err| format!("checkpoint deserialization failed: {err}"))?;
        let started = Instant::now();
        target
            .load_checkpoint(parsed)
            .map_err(|err| format!("checkpoint restore failed: {err}"))?;
        restore_samples_s.push(started.elapsed().as_secs_f64());
    }

    Ok(json!({
        "mode": "checkpoint",
        "profile": resolved_profile,
        "prefix_steps": prefix_steps,
        "checkpoint_json_bytes": bytes.len(),
        "checkpoint_postcard_bytes": postcard_bytes,
        "save_s": save_s,
        "deserialize_s": deserialize_s,
        "restore_samples_s": restore_samples_s,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

#[cfg(feature = "profiling")]
fn run_profile(cli: &Cli) -> Result<Value, String> {
    use hares_core::dwelling::DwellingProfilingSummary;

    cli.allow_only(&["profile", "days", "time-res", "reps"])?;
    let profile = parse_profile(cli.optional("profile").unwrap_or("accurate"))?;
    let days = cli.parse_i64("days", Some(45))?.expect("default");
    let time_res = cli.parse_i64("time-res", Some(900))?.expect("default");
    let reps = cli.parse_u64("reps", Some(3))?.expect("default") as usize;
    if reps == 0 {
        return Err("--reps must be positive".to_string());
    }
    let fixture_dir = default_fixture_dir();
    let make = || {
        HomeOptions {
            profile,
            hpxml: fixture_dir.join("home.xml"),
            schedule: Some(fixture_dir.join("in.schedules.csv")),
            weather: default_weather(),
            defaults: default_defaults(),
            bldg_id: 1,
            start_time: "2018-01-01T00:00:00-07:00".to_string(),
            duration_s: days * 86_400,
            time_res_s: time_res,
            warmup: WarmupChoice::Disabled,
            weather_year: None,
            civil_timezone: None,
        }
        .build_config()
    };

    let mut warm = Dwelling::from_config(make()?).map_err(|err| err.to_string())?;
    let resolved_profile = assert_resolved_profile(&warm, profile, "profile warm-up")?;
    warm.simulate().map_err(|err| err.to_string())?;
    let mut acc = DwellingProfilingSummary::default();
    let started = Instant::now();
    for _ in 0..reps {
        let mut dwelling = Dwelling::from_config(make()?).map_err(|err| err.to_string())?;
        dwelling.simulate().map_err(|err| err.to_string())?;
        let p = dwelling.profiling_summary();
        acc.environment += p.environment;
        acc.control += p.control;
        acc.ideal_capacity += p.ideal_capacity;
        acc.actors += p.actors;
        acc.dispatch += p.dispatch;
        acc.equipment += p.equipment;
        acc.envelope += p.envelope;
        acc.invariants += p.invariants;
        acc.state_snapshot += p.state_snapshot;
        acc.output += p.output;
        acc.accounting += p.accounting;
        acc.step_total += p.step_total;
    }
    let wall = started.elapsed().as_secs_f64();
    Ok(json!({
        "mode": "profile",
        "profile": resolved_profile,
        "days": days,
        "time_res_s": time_res,
        "reps": reps,
        "wall_s": wall,
        "phase_ms_per_run": {
            "environment": acc.environment.as_secs_f64() * 1e3 / reps as f64,
            "control": acc.control.as_secs_f64() * 1e3 / reps as f64,
            "ideal_capacity": acc.ideal_capacity.as_secs_f64() * 1e3 / reps as f64,
            "actors": acc.actors.as_secs_f64() * 1e3 / reps as f64,
            "dispatch": acc.dispatch.as_secs_f64() * 1e3 / reps as f64,
            "equipment": acc.equipment.as_secs_f64() * 1e3 / reps as f64,
            "envelope": acc.envelope.as_secs_f64() * 1e3 / reps as f64,
            "invariants": acc.invariants.as_secs_f64() * 1e3 / reps as f64,
            "state_snapshot": acc.state_snapshot.as_secs_f64() * 1e3 / reps as f64,
            "output": acc.output.as_secs_f64() * 1e3 / reps as f64,
            "accounting": acc.accounting.as_secs_f64() * 1e3 / reps as f64,
            "step_total": acc.step_total.as_secs_f64() * 1e3 / reps as f64,
        }
    }))
}

#[cfg(not(feature = "profiling"))]
fn run_profile(_cli: &Cli) -> Result<Value, String> {
    Err("profile mode requires building with --features profiling".to_string())
}

fn run() -> Result<Value, String> {
    let cli = parse_cli()?;
    match cli.mode.as_str() {
        "profile" => run_profile(&cli),
        "measure" => run_measure(&cli),
        "fleet" => run_fleet(&cli),
        "retained" => run_retained(&cli),
        "allocations" => run_allocations(&cli),
        "checkpoint" => run_checkpoint(&cli),
        other => Err(format!(
            "unknown mode {other:?}; expected profile, measure, fleet, retained, allocations, or checkpoint"
        )),
    }
}

fn main() {
    match run() {
        Ok(value) => println!("{value}"),
        Err(err) => {
            eprintln!("profile_sim: {err}");
            std::process::exit(2);
        }
    }
}
