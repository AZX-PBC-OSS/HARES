//! BESTEST fixture window construction and stepping shared by the timestep
//! convergence sweeps and the short-window Fast zero-ULP pins.
//!
//! A fixture template is loaded from `tests/fixtures/bestest`, the window's
//! start, length and timestep are rewritten into a temporary copy, and the
//! run steps the dwelling over the window while collecting its temperature
//! response and delivered HVAC energy.

use std::fs;
use std::path::PathBuf;

use hares_core::{Dwelling, ResolvedPhysicsProfile};
use hares_input::PhysicsProfile;

/// Loads one BESTEST fixture as the sweep template. The template's EPW path
/// is relative to the fixture file, so it is made absolute before the rewritten
/// copy is moved to an independent temporary directory.
pub(super) fn template_toml(fixture: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = root.join(format!("tests/fixtures/bestest/{fixture}.toml"));
    let original = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{} must be readable: {err}", path.display()));
    let epw_abs = root
        .join("data/examples/USA_CO_Denver.epw")
        .canonicalize()
        .expect("the Denver EPW exists");
    original.replace(
        "../../../data/examples/USA_CO_Denver.epw",
        &epw_abs.display().to_string(),
    )
}

/// Rewrites the template's window start, length and timestep. The start times
/// are the fixture's own year (2023): the winter fortnight opens on the year's
/// coldest floor (January 6, mid-January's cold snap building), the summer
/// fortnight opens two weeks before the free-float peak window the 600FF
/// band's peak lands in.
fn rewrite_window(template: &str, start_time: &str, duration_s: u64, time_res_s: u64) -> String {
    let template_start = "start_time = \"2023-01-01T00:00:00-07:00\"";
    assert!(
        template.contains(template_start),
        "the template's start_time line must be present to be rewritten"
    );
    let rewritten = template.replacen(template_start, &format!("start_time = \"{start_time}\""), 1);
    let lines: Vec<String> = rewritten
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("time_res =") {
                format!("time_res = {time_res_s}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    let rewritten = lines.join("\n").replacen(
        "duration = 31536000",
        &format!("duration = {duration_s}"),
        1,
    );
    assert!(
        rewritten.contains(&format!("start_time = \"{start_time}\""))
            && rewritten.contains(&format!("time_res = {time_res_s}"))
            && rewritten.contains(&format!("duration = {duration_s}")),
        "the template's start_time, time_res, and duration lines must be present to be rewritten"
    );
    rewritten
}

/// Sets `physics_profile` explicitly in the template's `[simulation]` table,
/// replacing an existing key or inserting one directly after the table header
/// so the profile cannot be silently omitted or duplicated.
fn with_explicit_profile(template: String, profile: PhysicsProfile) -> String {
    let profile_line = format!("physics_profile = \"{}\"", profile.as_str());
    let mut lines: Vec<String> = template.lines().map(str::to_owned).collect();
    let header_index = lines
        .iter()
        .position(|line| line.trim() == "[simulation]")
        .expect("the fixture template must declare a [simulation] table");
    let table_end = lines[header_index + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map(|offset| header_index + 1 + offset)
        .unwrap_or(lines.len());
    let existing = lines[header_index + 1..table_end]
        .iter()
        .position(|line| line.trim_start().starts_with("physics_profile"))
        .map(|offset| header_index + 1 + offset);
    match existing {
        Some(index) => lines[index] = profile_line,
        None => lines.insert(header_index + 1, profile_line),
    }
    let mut rewritten = lines.join("\n");
    rewritten.push('\n');
    rewritten
}

fn temp_window_toml(rewritten: &str) -> tempfile::NamedTempFile {
    let mut tmp = tempfile::Builder::new()
        .suffix(".toml")
        .tempfile()
        .expect("tempfile must be createable");
    std::io::Write::write_all(&mut tmp, rewritten.as_bytes())
        .expect("write to tempfile must succeed");
    tmp
}

/// The fortnight's metrics: the zone temperature extremes and mean over the
/// window, plus delivered heating and cooling energy for conditioned cases.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WindowResponse {
    pub(super) peak_temp_c: f64,
    pub(super) min_temp_c: f64,
    pub(super) mean_temp_c: f64,
    pub(super) heating_kwh: f64,
    pub(super) cooling_kwh: f64,
}

fn accumulate_window(dwelling: &mut Dwelling, time_res_s: u64) -> WindowResponse {
    let dt_hours = time_res_s as f64 / 3600.0;
    let steps = dwelling.clock.total_steps() as usize;
    let mut peak = f64::NEG_INFINITY;
    let mut min = f64::INFINITY;
    let mut sum = 0.0_f64;
    let mut samples = 0_usize;
    let mut heating_kwh = 0.0_f64;
    let mut cooling_kwh = 0.0_f64;
    for _ in 0..steps {
        let step = dwelling
            .step()
            .unwrap_or_else(|err| panic!("the {time_res_s} s window steps: {err}"));
        for (_, temp_c) in &step.zone_temperatures_c {
            peak = peak.max(*temp_c);
            min = min.min(*temp_c);
            sum += temp_c;
            samples += 1;
        }
        heating_kwh += step.hvac_heating_w / 1000.0 * dt_hours;
        cooling_kwh += step.hvac_cooling_w / 1000.0 * dt_hours;
    }
    WindowResponse {
        peak_temp_c: peak,
        min_temp_c: min,
        mean_temp_c: sum / samples.max(1) as f64,
        heating_kwh,
        cooling_kwh,
    }
}

pub(super) fn run_window(template: &str, start_time: &str, time_res_s: u64) -> WindowResponse {
    run_window_for_duration(template, start_time, 14 * 86_400, time_res_s)
}

pub(super) fn run_window_for_duration(
    template: &str,
    start_time: &str,
    duration_s: u64,
    time_res_s: u64,
) -> WindowResponse {
    let toml = temp_window_toml(&rewrite_window(
        template, start_time, duration_s, time_res_s,
    ));
    let mut dwelling = Dwelling::from_toml_config_with_reports(toml.path(), Some(Vec::new()))
        .unwrap_or_else(|err| panic!("the {time_res_s} s window builds: {err}"));
    accumulate_window(&mut dwelling, time_res_s)
}

pub(super) fn run_window_with_profile(
    template: &str,
    start_time: &str,
    time_res_s: u64,
    profile: PhysicsProfile,
) -> WindowResponse {
    run_window_for_duration_with_profile(template, start_time, 14 * 86_400, time_res_s, profile)
}

pub(super) fn run_window_for_duration_with_profile(
    template: &str,
    start_time: &str,
    duration_s: u64,
    time_res_s: u64,
    profile: PhysicsProfile,
) -> WindowResponse {
    let rewritten = with_explicit_profile(
        rewrite_window(template, start_time, duration_s, time_res_s),
        profile,
    );
    let toml = temp_window_toml(&rewritten);
    let mut dwelling = Dwelling::from_toml_config_with_reports(toml.path(), Some(Vec::new()))
        .unwrap_or_else(|err| panic!("the {time_res_s} s {profile} window builds: {err}"));
    let expected = match profile {
        PhysicsProfile::Accurate => ResolvedPhysicsProfile::Accurate,
        PhysicsProfile::Fast => ResolvedPhysicsProfile::Fast,
    };
    assert_eq!(
        dwelling.resolved_model().physics.profile,
        expected,
        "a fixture declaring physics_profile = \"{profile}\" must assemble as {expected:?}"
    );
    accumulate_window(&mut dwelling, time_res_s)
}
