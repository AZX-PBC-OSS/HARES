//! OCHRE zero-order held weather generated on demand for the Rust tests.
//!
//! `hold_weather_text` matches `python/hares/adapters/ochre.py::hold_weather`
//! byte for byte: header lines 1 to 7 verbatim, line 8 DATA PERIODS
//! records-per-hour set to `3600 / time_res_s`, each hourly record repeated
//! once per sub-interval with its minute field at the sub-interval's end, and
//! OCHRE's fixed 30-minute phase shift (a block's second half carries its own
//! values from field 6 onward, its first half the previous hour's, with hour
//! 0 backfilled from itself).
//!
//! `HeldWeatherFiles` writes held files into one temporary directory, keyed
//! by `(hourly source, step)` and removed when the guard drops, so no test
//! writes into the repository tree or leaves a stray file behind.
#![allow(dead_code)] // Shared `#[path]` test support; not every test binary uses every item.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const MINUTES_PER_HOUR: u32 = 60;
const SECONDS_PER_HOUR: u32 = 3600;
const DATA_PERIODS_LINE: usize = 7;
const FIRST_DATA_LINE: usize = 8;

#[derive(Debug)]
pub enum HoldWeatherError {
    InvalidStep {
        time_res_s: u32,
    },
    InvalidSource {
        reason: String,
    },
    InvalidWeatherOverride {
        fixture: PathBuf,
        override_path: PathBuf,
        reason: String,
    },
    Io {
        context: String,
        source: io::Error,
    },
}

impl fmt::Display for HoldWeatherError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStep { time_res_s } => write!(
                formatter,
                "time_res_s must be positive and divide the hour in whole minutes, got {time_res_s}"
            ),
            Self::InvalidSource { reason } => formatter.write_str(reason),
            Self::InvalidWeatherOverride {
                fixture,
                override_path,
                reason,
            } => write!(
                formatter,
                "fixture {}: weather override {} is not a regular file ({reason})",
                fixture.display(),
                override_path.display()
            ),
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
        }
    }
}

impl std::error::Error for HoldWeatherError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The canonical hourly Denver EPW the OCHRE-compared fixtures share.
pub fn denver_hourly_epw() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw")
}

/// Resolves a parity fixture's hourly weather source: a case-local
/// `weather.epw` override when present, else the shared canonical Denver
/// hourly file. An override path that exists but is not a regular file
/// (including a directory or dangling symbolic link) fails closed instead of
/// falling back to the shared file.
pub fn parity_hourly_epw(fixture_dir: &Path) -> Result<PathBuf, HoldWeatherError> {
    let override_epw = fixture_dir.join("weather.epw");
    match fs::symlink_metadata(&override_epw) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(denver_hourly_epw()),
        Err(err) => Err(HoldWeatherError::Io {
            context: format!(
                "inspecting weather override {} for fixture {}",
                override_epw.display(),
                fixture_dir.display()
            ),
            source: err,
        }),
        Ok(_) => match fs::metadata(&override_epw) {
            Ok(metadata) if metadata.is_file() => Ok(override_epw),
            Ok(metadata) => Err(HoldWeatherError::InvalidWeatherOverride {
                fixture: fixture_dir.to_path_buf(),
                override_path: override_epw,
                reason: if metadata.is_dir() {
                    "directory".to_string()
                } else {
                    "special file".to_string()
                },
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Err(HoldWeatherError::InvalidWeatherOverride {
                    fixture: fixture_dir.to_path_buf(),
                    override_path: override_epw,
                    reason: "dangling symbolic link".to_string(),
                })
            }
            Err(err) => Err(HoldWeatherError::Io {
                context: format!(
                    "resolving weather override {} for fixture {}",
                    override_epw.display(),
                    fixture_dir.display()
                ),
                source: err,
            }),
        },
    }
}

/// Returns the OCHRE hold of an hourly EPW source at `time_res_s` seconds.
///
/// The source must be hourly (its DATA PERIODS records-per-hour field must be
/// 1), and `time_res_s` must be positive, divide the hour, and yield a
/// records-per-hour count that divides 60, matching the Python adapter.
pub fn hold_weather_text(source: &str, time_res_s: u32) -> Result<String, HoldWeatherError> {
    let (records_per_hour, step_minutes, half_hour_minute) = hold_parameters(time_res_s)?;

    let lines: Vec<&str> = source.lines().collect();
    if lines.len() <= FIRST_DATA_LINE {
        return Err(HoldWeatherError::InvalidSource {
            reason: "EPW file has no data records".to_string(),
        });
    }

    let data_periods_line = lines[DATA_PERIODS_LINE];
    let data_periods_fields: Vec<&str> = data_periods_line.split(',').collect();
    let first_field = data_periods_fields.first().copied().unwrap_or("").trim();
    if first_field != "DATA PERIODS" {
        return Err(HoldWeatherError::InvalidSource {
            reason: format!("header line 8 must be DATA PERIODS, got `{first_field}`"),
        });
    }
    let records_per_hour_field = data_periods_fields
        .get(2)
        .ok_or_else(|| HoldWeatherError::InvalidSource {
            reason: "header line 8 carries no records-per-hour field".to_string(),
        })?
        .trim();
    let source_records_per_hour: i64 =
        records_per_hour_field
            .parse()
            .map_err(|_| HoldWeatherError::InvalidSource {
                reason: format!(
                    "header line 8 records-per-hour field must be an integer, got `{records_per_hour_field}`"
                ),
            })?;
    if source_records_per_hour != 1 {
        return Err(HoldWeatherError::InvalidSource {
            reason: format!(
                "the source weather file must be hourly (one record per hour), got {source_records_per_hour} records per hour"
            ),
        });
    }

    let mut out = String::with_capacity(
        source
            .len()
            .saturating_mul(records_per_hour as usize)
            .saturating_add(1),
    );
    for (index, line) in lines[..FIRST_DATA_LINE].iter().enumerate() {
        if index == DATA_PERIODS_LINE {
            let mut fields: Vec<&str> = line.split(',').collect();
            let count = records_per_hour.to_string();
            fields[2] = &count;
            out.push_str(&fields.join(","));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }

    let minutes: Vec<String> = (1..=records_per_hour)
        .map(|sub| (sub * step_minutes).to_string())
        .collect();
    let mut previous_rest: Option<&str> = None;
    for (record_index, line) in lines[FIRST_DATA_LINE..].iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let (head, rest) = split_record(line).ok_or_else(|| HoldWeatherError::InvalidSource {
            reason: format!(
                "data record on line {} has fewer than six comma-separated fields",
                FIRST_DATA_LINE + record_index + 1
            ),
        })?;
        let first_half_rest = previous_rest.unwrap_or(rest);
        for (sub, minute) in minutes.iter().enumerate() {
            let minute_number = (sub as u32 + 1) * step_minutes;
            let source_rest = if minute_number > half_hour_minute {
                rest
            } else {
                first_half_rest
            };
            out.push_str(head);
            out.push_str(minute);
            out.push(',');
            out.push_str(source_rest);
            out.push('\n');
        }
        previous_rest = Some(rest);
    }

    Ok(out)
}

/// A temporary directory of held-weather files, generated once per
/// `(hourly source, step)` and removed when the guard drops.
#[derive(Debug)]
pub struct HeldWeatherFiles {
    dir: tempfile::TempDir,
    generated: BTreeMap<(PathBuf, u32), PathBuf>,
}

impl HeldWeatherFiles {
    pub fn new() -> Result<Self, HoldWeatherError> {
        let dir = tempfile::tempdir().map_err(|source| HoldWeatherError::Io {
            context: "creating the held-weather temporary directory".to_string(),
            source,
        })?;
        Ok(Self {
            dir,
            generated: BTreeMap::new(),
        })
    }

    /// Generates the held file for `hourly_source` at `time_res_s` on first
    /// request and returns its path inside this guard's temporary directory.
    pub fn path(
        &mut self,
        hourly_source: &Path,
        time_res_s: u32,
    ) -> Result<&Path, HoldWeatherError> {
        let key = (hourly_source.to_path_buf(), time_res_s);
        if !self.generated.contains_key(&key) {
            let source_text =
                fs::read_to_string(hourly_source).map_err(|source| HoldWeatherError::Io {
                    context: format!("reading hourly weather file {}", hourly_source.display()),
                    source,
                })?;
            let held = hold_weather_text(&source_text, time_res_s)?;
            let file_name = format!(
                "weather_ochre_hold_{time_res_s}s_{}.epw",
                self.generated.len()
            );
            let path = self.dir.path().join(file_name);
            fs::write(&path, held).map_err(|source| HoldWeatherError::Io {
                context: format!("writing held weather file {}", path.display()),
                source,
            })?;
            self.generated.insert(key.clone(), path);
        }
        Ok(self
            .generated
            .get(&key)
            .expect("the held weather path was inserted above"))
    }
}

fn hold_parameters(time_res_s: u32) -> Result<(u32, u32, u32), HoldWeatherError> {
    if time_res_s == 0 {
        return Err(HoldWeatherError::InvalidStep { time_res_s });
    }
    let records_per_hour = SECONDS_PER_HOUR / time_res_s;
    if !SECONDS_PER_HOUR.is_multiple_of(time_res_s)
        || !MINUTES_PER_HOUR.is_multiple_of(records_per_hour)
    {
        return Err(HoldWeatherError::InvalidStep { time_res_s });
    }
    let step_minutes = time_res_s / 60;
    let half_hour_minute = MINUTES_PER_HOUR / 2 / step_minutes * step_minutes;
    Ok((records_per_hour, step_minutes, half_hour_minute))
}

/// Splits a data record into the prefix through the hour field (with the
/// comma before the minute field) and the suffix from field 6 onward.
fn split_record(line: &str) -> Option<(&str, &str)> {
    let mut commas = line.match_indices(',').map(|(index, _)| index);
    let before_minute = commas.nth(3)?;
    let after_minute = commas.next()?;
    Some((&line[..=before_minute], &line[after_minute + 1..]))
}
